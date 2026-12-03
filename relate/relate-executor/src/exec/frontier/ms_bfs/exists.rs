//! Batched correlated `EXISTS` / `NOT EXISTS` evaluation over 64-lane MS-BFS.

use std::collections::BTreeSet;
use std::ops::ControlFlow;

use relate_core::{NodeId, Result, Value};
use relate_ir::{Clause, Direction, Expr, PathPattern, PatternElement, UnaryOp};
use relate_names::SmallName;

use crate::ctx::ExecCtx;
use crate::eval::{eval, predicate_value_holds};
use crate::exec::candidates::node_ok;
use crate::exec::graph_stats::GraphStats;
use crate::exec::kernels::memo::Memoized;
use crate::exec::kernels::program::NodePred;
use crate::exec::pattern_policies::{reduce_row, MatchReduce, ReduceSink, RowFold};
use crate::exec::pushdown::{and_conjuncts, flatten_and_owned};
use crate::exec::sink::SinkProjection;
use crate::pattern_walk::node_candidates;
use crate::row::Row;

use super::super::frontier_match::{
    boundary, compile_frontier, BoundaryPair, Consumer, FrontierContract,
};
use super::super::frontier_run::{single_quantified, target_statically_empty};
use super::super::frontier_tables::arms;
use super::super::nfa::Pool;
use super::{eligible, sweep_chunk, ChunkLanes, MsBfsWorkspace, SeedLookup, LANES};

/// Reusable-workspace 64-lane correlated `EXISTS` evaluator.
///
/// Retires hit lanes immediately (`active &= !live`) as soon as a target node
/// admits, halting each chunk early when `active == 0`.
pub(super) fn exists_batch_with_ws(
    ctx: ExecCtx<'_>,
    contract: &FrontierContract<'_>,
    ws: &mut MsBfsWorkspace,
    sources: &[NodeId],
) -> Result<Vec<bool>> {
    let mut results = vec![false; sources.len()];
    if sources.is_empty() || target_statically_empty(ctx, &contract.target) {
        return Ok(results);
    }
    #[cfg(test)]
    super::record_engagement();

    let resolved = arms(ctx.graph, &contract.nfa);
    let types = &resolved[0][0].types;
    let start_pred = Memoized(&contract.start);
    let mut start_prepared = None;
    let target_pred = Memoized(&contract.target);
    let mut target_prepared = None;
    let pair = contract.consumer.pair();

    let needs_undirected_self = pair == BoundaryPair::Unconstrained
        && contract.nfa.min_hops == 1
        && contract.nfa.transitions[0].direction == Direction::Both
        && contract.pool == Pool::Default
        && contract.nfa.max_hops.unwrap_or(u32::MAX) >= 1;

    let mut chunk = ChunkLanes::new();
    let mut pos = 0usize;
    while pos < sources.len() {
        chunk.clear();
        while pos < sources.len() {
            let src = sources[pos];
            if !start_pred.admits(&mut start_prepared, ctx, src)? {
                pos += 1;
                continue;
            }
            if !chunk.try_push(pos, src) {
                break;
            }
            pos += 1;
        }
        if chunk.unique.is_empty() {
            continue;
        }
        let mut seed_target_mask = 0u64;
        if needs_undirected_self {
            for (lane, &seed) in chunk.unique.iter().enumerate() {
                if target_pred.admits(&mut target_prepared, ctx, seed)? {
                    seed_target_mask |= 1u64 << lane;
                }
            }
        }
        let lookup =
            (pair == BoundaryPair::Distinct).then(|| SeedLookup::from_seeds(&chunk.unique));
        let mut hit_mask = 0u64;
        let _ = sweep_chunk(
            ws,
            ctx.graph,
            contract,
            types,
            &chunk.unique,
            |seed| {
                let lane = chunk
                    .unique
                    .iter()
                    .position(|&s| s == seed)
                    .expect("undirected self-check seed belongs to chunk");
                Ok((seed_target_mask & (1u64 << lane)) != 0)
            },
            |node, arrived_lanes, active| {
                let mut live = arrived_lanes & *active;
                if let Some(ref lookup) = lookup {
                    live &= !lookup.self_bit(node);
                }
                if live == 0 {
                    return Ok(ControlFlow::Continue(()));
                }
                if target_pred.admits(&mut target_prepared, ctx, node)? {
                    hit_mask |= live;
                    *active &= !live;
                    if *active == 0 {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            },
        )?;
        let mut bits = hit_mask;
        while bits != 0 {
            let lane = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            for &src_idx in &chunk.members[lane] {
                results[src_idx] = true;
            }
        }
    }
    Ok(results)
}

/// An extracted top-level correlated `[NOT] EXISTS { (s)-[:R*]->(:T) }`
/// conjunct compiled into a `FrontierContract` eligible for MS-BFS.
pub(crate) struct BatchExistsConjunct<'a> {
    negated: bool,
    seed_var: SmallName,
    /// All variables mentioned anywhere in the `EXISTS` subquery (boundary,
    /// interior, relationship, path, `WHERE`). Entering rows must not bind any
    /// variable in this set other than `seed_var`.
    sub_vars: BTreeSet<SmallName>,
    contract: FrontierContract<'a>,
    other_conjuncts: Vec<Expr>,
}

/// Inspect `where_expr` for a top-level `AND` conjunct of the form
/// `EXISTS { MATCH (s)-[:R*]->(:T) [WHERE ...] }` or its `NOT` negation
/// whose subquery compiles via `compile_frontier(..., Consumer::Exists, ...)`
/// and passes [`eligible`].
fn extract_batch_exists<'a>(
    ctx: ExecCtx<'_>,
    where_expr: &'a Expr,
    required_var: Option<&SmallName>,
) -> Option<BatchExistsConjunct<'a>> {
    let mut flat_refs: Vec<&'a Expr> = Vec::new();
    and_conjuncts(where_expr, &mut flat_refs);
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);

    for (idx, &expr) in flat_refs.iter().enumerate() {
        let (negated, query) = match expr {
            Expr::ExistsSubquery { query } => (false, query),
            Expr::Unary {
                op: UnaryOp::Not,
                expr: inner,
            } => match inner.as_ref() {
                Expr::ExistsSubquery { query } => (true, query),
                _ => continue,
            },
            _ => continue,
        };
        if relate_planner::query_any_clause(query, &mut crate::exec::mutates_store) {
            continue;
        }
        if !query.is_single_flat_part() {
            continue;
        }
        let [Clause::Match {
            optional: false,
            match_mode,
            patterns: sub_patterns,
            where_clause: sub_where,
            search: None,
            ..
        }] = query.parts[0].clauses.as_slice()
        else {
            continue;
        };
        let Some(sub_pat) = single_quantified(ctx.graph.base(), sub_patterns) else {
            continue;
        };
        let Some((sub_start, _)) = boundary(sub_pat) else {
            continue;
        };
        let Some(seed_var) = sub_start.variable.as_ref() else {
            continue;
        };
        if let Some(req) = required_var {
            if seed_var != req {
                continue;
            }
        }
        let sub_conjuncts = sub_where
            .as_ref()
            .map(flatten_and_owned)
            .unwrap_or_default();
        let Ok(contract) = compile_frontier(
            ctx.graph.base(),
            sub_patterns,
            *match_mode,
            &sub_conjuncts,
            &[Row::new()],
            Consumer::Exists {
                pair: BoundaryPair::Unconstrained,
            },
            &stats,
            ctx.params,
        ) else {
            continue;
        };
        if !eligible(&contract, ctx.graph) {
            continue;
        }
        let mut sub_vars = BTreeSet::new();
        relate_ir::exists_outer_vars(query, &mut sub_vars);
        let mut other_conjuncts = Vec::with_capacity(flat_refs.len().saturating_sub(1));
        for (j, &c) in flat_refs.iter().enumerate() {
            if j != idx {
                other_conjuncts.push(c.clone());
            }
        }
        return Some(BatchExistsConjunct {
            negated,
            seed_var: seed_var.clone(),
            sub_vars,
            contract,
            other_conjuncts,
        });
    }
    None
}

/// Whether `row` binds any variable mentioned in `sub_vars` other than `seed_var`.
/// Such an outer correlation constrains the subquery beyond `seed_var`, so
/// batched MS-BFS must decline to per-row evaluation.
fn row_correlates_other_sub_var(
    row: &Row,
    seed_var: &SmallName,
    sub_vars: &BTreeSet<SmallName>,
) -> bool {
    row.keys()
        .any(|name| seed_var != name.as_str() && sub_vars.iter().any(|v| v == name.as_str()))
}

/// Evaluate all `other_conjuncts` on `row`, returning `true` iff every conjunct holds.
fn other_conjuncts_hold(ctx: ExecCtx<'_>, row: &Row, conjuncts: &[Expr]) -> Result<bool> {
    for expr in conjuncts {
        if !predicate_value_holds(&eval(ctx.graph, row, expr, ctx.params)?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Batched correlated `EXISTS` fast path for a single-node `MATCH (s:S) WHERE [NOT] EXISTS { (s)-[:R*]->(:T) }`.
///
/// Streams candidates in 64-node chunks through [`exists_batch_with_ws`] and
/// feeds surviving rows directly into `projection` / `fold` (or `on_row` for
/// unreduced rows) without materializing an unbounded intermediate `Vec<Row>`.
/// Returns `Ok(true)` if the batch path served the clause, `Ok(false)` to
/// decline cleanly to the caller.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_match_exists_batch(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    has_cap: bool,
    projection: Option<&SinkProjection<'_>>,
    fold: Option<&dyn RowFold>,
    mut on_row: impl FnMut(Row) -> Result<()>,
) -> Result<bool> {
    if optional || has_cap || rows.is_empty() {
        return Ok(false);
    }
    let Some(where_expr) = where_clause else {
        return Ok(false);
    };
    let [pattern] = patterns else {
        return Ok(false);
    };
    if pattern.selector.is_some()
        || pattern.has_path_name()
        || pattern.where_clause.is_some()
        || pattern.is_shortest_path_function
    {
        return Ok(false);
    }
    let [PatternElement::Node(outer_node)] = pattern.elements.as_slice() else {
        return Ok(false);
    };
    // An inline node `WHERE` (`(s:S WHERE ...)`) is evaluated by the walker's
    // `candidate_passes`; decline cleanly rather than bypassing it.
    if outer_node.where_clause.is_some() {
        return Ok(false);
    }
    let Some(outer_var) = outer_node.variable.as_ref() else {
        return Ok(false);
    };
    let Some(extracted) = extract_batch_exists(ctx, where_expr, Some(outer_var)) else {
        return Ok(false);
    };

    let reduce = (projection.is_some() || fold.is_some()).then_some(MatchReduce {
        sink: ReduceSink::select(projection, fold),
        patterns,
        // Both `other_conjuncts` and the EXISTS conjunct are evaluated here.
        where_clause: None,
        params: ctx.params,
        single_input: false,
    });

    if rows.len() == 1 && rows[0].is_empty() {
        let candidates = node_candidates(
            ctx.graph,
            outer_node,
            &Row::new(),
            ctx.params,
            &extracted.other_conjuncts,
        )?;
        if candidates.len() < 2 {
            return Ok(false);
        }
        let mut ws = MsBfsWorkspace::new(ctx.graph)?;
        let mut chunk_ids: Vec<NodeId> = Vec::with_capacity(LANES);
        let mut chunk_rows: Vec<Row> = Vec::with_capacity(LANES);
        for chunk in candidates.chunks(LANES) {
            ctx.graph.cancel_tick()?;
            chunk_ids.clear();
            chunk_rows.clear();
            for &id in chunk {
                if !node_ok(ctx.graph, id, outer_node, &Row::new(), ctx.params)? {
                    continue;
                }
                let Some(node) = ctx.graph.node(id) else {
                    continue;
                };
                let mut row = Row::new();
                row.insert(outer_var.to_string(), Value::from_node(node));
                if !other_conjuncts_hold(ctx, &row, &extracted.other_conjuncts)? {
                    continue;
                }
                chunk_ids.push(id);
                chunk_rows.push(row);
            }
            if chunk_ids.is_empty() {
                continue;
            }
            for _ in 0..chunk_ids.len() {
                ctx.graph.nested_evals().tick()?;
            }
            let hits = exists_batch_with_ws(ctx, &extracted.contract, &mut ws, &chunk_ids)?;
            for (row, exists) in chunk_rows.drain(..).zip(hits) {
                if exists ^ extracted.negated {
                    if let Some(landed) = reduce_row(ctx.graph, row, reduce.as_ref())? {
                        on_row(landed)?;
                    }
                }
            }
        }
        return Ok(true);
    }

    // Multiple entering rows: engage only when >= 2 rows, every row binds
    // `outer_var`, and no entering row correlates another variable in `sub_pat`.
    if rows.len() < 2
        || rows.iter().any(|r| {
            r.get_name(outer_var).is_none()
                || row_correlates_other_sub_var(r, &extracted.seed_var, &extracted.sub_vars)
        })
    {
        return Ok(false);
    }
    let mut ws = MsBfsWorkspace::new(ctx.graph)?;
    let mut chunk_ids: Vec<NodeId> = Vec::with_capacity(LANES);
    let mut chunk_rows: Vec<&Row> = Vec::with_capacity(LANES);
    for chunk in rows.chunks(LANES) {
        ctx.graph.cancel_tick()?;
        chunk_ids.clear();
        chunk_rows.clear();
        for entering in chunk {
            let Some(Value::Node(n)) = entering.get_name(outer_var) else {
                continue;
            };
            if !node_ok(ctx.graph, n.id, outer_node, entering, ctx.params)? {
                continue;
            }
            if !other_conjuncts_hold(ctx, entering, &extracted.other_conjuncts)? {
                continue;
            }
            chunk_ids.push(n.id);
            chunk_rows.push(entering);
        }
        if chunk_ids.is_empty() {
            continue;
        }
        for _ in 0..chunk_ids.len() {
            ctx.graph.nested_evals().tick()?;
        }
        let hits = exists_batch_with_ws(ctx, &extracted.contract, &mut ws, &chunk_ids)?;
        for (entering, exists) in chunk_rows.drain(..).zip(hits) {
            if exists ^ extracted.negated {
                if let Some(landed) = reduce_row(ctx.graph, entering.clone(), reduce.as_ref())? {
                    on_row(landed)?;
                }
            }
        }
    }
    Ok(true)
}

/// Compile a clause's `WHERE` once ahead of a per-row loop, returning a
/// [`BatchExistsConjunct`] when a top-level correlated `[NOT] EXISTS` conjunct
/// is eligible for MS-BFS filtering.
pub(crate) fn prepare_batch_exists<'a>(
    ctx: ExecCtx<'_>,
    where_clause: Option<&'a Expr>,
) -> Option<BatchExistsConjunct<'a>> {
    extract_batch_exists(ctx, where_clause?, None)
}

/// Batched correlated `EXISTS` filter for an already-matched batch of `>= 2`
/// rows (e.g. a multi-hop `MATCH` followed by `WHERE [NOT] EXISTS { ... }`).
///
/// Streams surviving rows by move into `on_row` (zero row clones) and returns
/// `Ok(true)` if engaged, or leaves `matched` untouched and returns `Ok(false)`
/// to decline cleanly to normal per-row `candidate_passes`.
pub(crate) fn try_filter_rows_exists_batch(
    ctx: ExecCtx<'_>,
    patterns: &[PathPattern],
    extracted: &BatchExistsConjunct<'_>,
    matched: &mut Vec<Row>,
    mut on_row: impl FnMut(Row) -> Result<()>,
) -> Result<bool> {
    if matched.len() < 2 {
        return Ok(false);
    }
    // Every row must bind `seed_var` to a `Node` and must not bind any other
    // variable referenced inside the `EXISTS` subquery.
    if matched.iter().any(|r| {
        !matches!(r.get_name(&extracted.seed_var), Some(Value::Node(_)))
            || row_correlates_other_sub_var(r, &extracted.seed_var, &extracted.sub_vars)
    }) {
        return Ok(false);
    }
    let mut ws = MsBfsWorkspace::new(ctx.graph)?;
    let mut chunk_ids: Vec<NodeId> = Vec::with_capacity(LANES);
    let mut chunk_rows: Vec<Row> = Vec::with_capacity(LANES);
    let owned = std::mem::take(matched);
    let mut iter = owned.into_iter();
    loop {
        ctx.graph.cancel_tick()?;
        chunk_ids.clear();
        chunk_rows.clear();
        for candidate in iter.by_ref().take(LANES) {
            if !crate::eval::candidate_passes(ctx.graph, patterns, None, &candidate, ctx.params)? {
                continue;
            }
            if !other_conjuncts_hold(ctx, &candidate, &extracted.other_conjuncts)? {
                continue;
            }
            if let Some(Value::Node(n)) = candidate.get_name(&extracted.seed_var) {
                chunk_ids.push(n.id);
                chunk_rows.push(candidate);
            }
        }
        if chunk_ids.is_empty() {
            if iter.len() == 0 {
                break;
            }
            continue;
        }
        for _ in 0..chunk_ids.len() {
            ctx.graph.nested_evals().tick()?;
        }
        let hits = exists_batch_with_ws(ctx, &extracted.contract, &mut ws, &chunk_ids)?;
        for (candidate, exists) in chunk_rows.drain(..).zip(hits) {
            if exists ^ extracted.negated {
                on_row(candidate)?;
            }
        }
    }
    Ok(true)
}
