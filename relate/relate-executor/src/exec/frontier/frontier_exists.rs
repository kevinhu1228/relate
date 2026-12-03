//! The frontier family's `EXISTS` probe arm: unreachable-target short-circuit,
//! pinned-target / bound-endpoint admission, and early-halt level-synchronous
//! BFS (`run_with_halt` / multi-seed MS-BFS).

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::{NodeId, Result, Value};
use relate_ir::{Expr, MatchMode, PathPattern};

use crate::ctx::ExecCtx;
use crate::eval::{eval, expr_vars};
use crate::metrics::WalkStart;
use crate::row::Row;

use super::super::graph_stats::GraphStats;
use super::super::pushdown::{match_scope, Residual};
use super::super::record_walk_start;
use super::frontier::{self, WalkBudget};
use super::frontier_match::{
    boundary, compile_frontier, names_boundary_only, BoundaryPair, Consumer, FrontierContract,
};
use super::frontier_run::{admit_endpoint, bind_boundary, recorded_run, seeds, single_quantified};
use super::frontier_tables::FrontierTables;
use super::rearival::RuleBuffers;
use crate::exec::kernels::memo::Memoized;
use crate::exec::kernels::program::{NodePred, NodeTarget};

/// Whether `target`'s static label conjunction is guaranteed to admit zero
/// nodes in `ctx.graph` without scanning or traversing.
///
/// Returns `false` whenever a write overlay is active (uncommitted writes may
/// carry labels absent from the base interner or label index).
pub(super) fn target_statically_empty(ctx: ExecCtx<'_>, target: &NodeTarget<'_>) -> bool {
    if ctx.graph.has_write_overlay() || !target.pattern.labels_serve_by_name() {
        return false;
    }
    let base = ctx.graph.base();
    target.pattern.labels.iter().any(|(label, token)| {
        let id = token.id_or_else(|| label.with_str(|text| base.interned_label_id(text)));
        match id {
            None => true,
            Some(lid) => base.label_count_by_id(lid) == 0,
        }
    })
}

/// The EXISTS arm (ADR-0478 Decision 2's first shape): a witness existence
/// answer — a pair reaching an accepting state is a witness, the target's
/// admission, pinned-target match, boundary-pair constraint, and counted
/// expression deciding which. `Ok(None)` is the decline — the exists probe
/// keeps its seek.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_frontier_exists(
    ctx: ExecCtx<'_>,
    patterns: &[PathPattern],
    row: &Row,
    match_mode: MatchMode,
    conjuncts: &[Expr],
    counted: Option<&Expr>,
    stats: &GraphStats<'_>,
) -> Result<Option<bool>> {
    let Some(pattern) = single_quantified(ctx.graph.base(), patterns) else {
        return Ok(None);
    };
    if let Some(counted) = counted {
        let Some((start, target)) = boundary(pattern) else {
            return Ok(None);
        };
        let mut vars = HashSet::new();
        expr_vars(counted, &mut vars);
        if !names_boundary_only(&vars, start, target) {
            return Ok(None);
        }
    }
    let contract = match compile_frontier(
        ctx.graph.base(),
        patterns,
        match_mode,
        conjuncts,
        std::slice::from_ref(row),
        Consumer::Exists {
            pair: BoundaryPair::Unconstrained,
        },
        stats,
        ctx.params,
    ) {
        Ok(contract) => contract,
        Err(_) => return Ok(None),
    };
    if target_statically_empty(ctx, &contract.target) {
        return Ok(Some(false));
    }

    let target_pred = Memoized(&contract.target);
    let mut target_prepared = None;
    let pinned_target = match contract
        .target
        .pattern
        .variable
        .as_ref()
        .and_then(|name| row.get_name(name))
    {
        None => None,
        Some(Value::Node(t)) => {
            if !target_pred.admits(&mut target_prepared, ctx, t.id)? {
                return Ok(Some(false));
            }
            Some(t.id)
        }
        // Bound to Null or a non-Node value: prebound node reconciliation fails.
        Some(_) => return Ok(Some(false)),
    };

    let residual = Residual {
        conjuncts,
        scope: &match_scope(ctx.graph, row, std::slice::from_ref(contract.pattern)),
    };
    let seed_list = seeds(ctx, &contract, row, &residual)?;
    if seed_list.is_empty() {
        return Ok(Some(false));
    }

    record_walk_start(WalkStart::seed_side_forward());
    let pair = contract.consumer.pair();

    if seed_list.len() >= 2 && super::ms_bfs::eligible(&contract, ctx.graph) {
        let mut ws = super::ms_bfs::MsBfsWorkspace::new(ctx.graph)?;
        let flow = super::ms_bfs::run_endpoints_batch(
            ctx,
            &contract,
            &mut ws,
            &seed_list,
            |seed_idx, endpoint| {
                let s = seed_list[seed_idx];
                if endpoint_hits(
                    ctx,
                    &contract,
                    target_pred,
                    &mut target_prepared,
                    pinned_target,
                    pair,
                    counted,
                    s,
                    endpoint,
                )? {
                    Ok(ControlFlow::Break(()))
                } else {
                    Ok(ControlFlow::Continue(()))
                }
            },
        )?;
        return Ok(Some(flow.is_break()));
    }

    let mut tables = FrontierTables::new(contract.nfa.states as usize);
    let mut bufs = RuleBuffers::new();
    for seed in seed_list {
        ctx.graph.cancel_tick()?;
        let mut checked = 0usize;
        let mut found = false;
        let outcome = frontier::run_with_halt(
            ctx,
            seed,
            &contract.nfa,
            WalkBudget::standard(),
            contract.pool,
            &mut tables,
            &mut bufs,
            |_parents, endpoints| {
                for ep in &endpoints[checked..] {
                    ctx.graph.cancel_tick()?;
                    if endpoint_hits(
                        ctx,
                        &contract,
                        target_pred,
                        &mut target_prepared,
                        pinned_target,
                        pair,
                        counted,
                        seed,
                        ep.node,
                    )? {
                        found = true;
                        return Ok(true);
                    }
                }
                checked = endpoints.len();
                Ok(false)
            },
        )?;
        let walked = match recorded_run(outcome) {
            Ok(w) => w,
            Err(_) => return Ok(None),
        };
        if found {
            return Ok(Some(true));
        }
        // Check any endpoints appended by the post-BFS below-min candidate pass.
        for ep in &walked.endpoints[checked..] {
            ctx.graph.cancel_tick()?;
            if endpoint_hits(
                ctx,
                &contract,
                target_pred,
                &mut target_prepared,
                pinned_target,
                pair,
                counted,
                seed,
                ep.node,
            )? {
                return Ok(Some(true));
            }
        }
        tables = walked.reclaim();
    }
    Ok(Some(false))
}

#[allow(clippy::too_many_arguments)]
fn endpoint_hits<P: NodePred>(
    ctx: ExecCtx<'_>,
    contract: &FrontierContract<'_>,
    target_pred: P,
    target_prepared: &mut Option<P::Prepared>,
    pinned_target: Option<NodeId>,
    pair: BoundaryPair,
    counted: Option<&Expr>,
    seed: NodeId,
    endpoint: NodeId,
) -> Result<bool> {
    match pinned_target {
        Some(pinned) => {
            if endpoint != pinned || !pair.admits(seed, endpoint) {
                return Ok(false);
            }
        }
        None => {
            if !admit_endpoint(target_pred, target_prepared, pair, ctx, seed, endpoint)? {
                return Ok(false);
            }
        }
    }
    let Some(counted) = counted else {
        return Ok(true);
    };
    let mut row = Row::new();
    bind_boundary(&mut row, ctx, contract, seed, endpoint);
    Ok(!eval(ctx.graph, &row, counted, ctx.params)?.is_null())
}
