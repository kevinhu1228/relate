//! `MATCH` clause driver: the operator ladder that picks how a clause
//! runs (batch chain, contracted kernel, or this module's row loop), the
//! row loop itself, the OPTIONAL-miss null binder, and the per-pattern
//! loop. The
//! predicate-filter policy the row loop consults lives one module down,
//! in `predicates`; the one engine fork each per-path dispatch routes
//! through lives in [`super::one_path`]; the LABS-348 hub join the
//! multi-pattern loop tries at its pattern-0→pattern-1 boundary lives
//! in [`super::hub_join`]. The classic walker's terminal named-path
//! binder ([`super::named_path::bind_named_path`]) lives beside its one
//! caller in `named_path`, so this driver's reads stay strictly downward.

use std::cell::Cell;

use relate_core::Result;
use relate_ir::{Clause, Expr, MatchMode, PathPattern};
use relate_names::SmallName;
use relate_planner::MatchStrategy;

use crate::ctx::ExecCtx;
use crate::eval::candidate_passes;
use crate::frontier_decline::FrontierDeclineReason;
use crate::metrics::KernelRung;
use crate::overlay::ExecGraph;
use crate::row::{Row, RowRung};
use crate::UsedSet;

use super::batch::try_scan_filter_batch;
use super::expr_safety::is_bare_node_scan_of;
use super::frontier::frontier_run::{try_frontier_rows, FrontierRows};
use super::hash_join::hash_join_answer;
use super::kernels;
use super::one_path::{match_one_path, ResolvedPatterns};
use super::pattern_policies::binds_a_null_in_any;
use super::pattern_policies::{MatchReduce, MatchTail, ReduceSink, RowFold};
use super::pushdown::{flatten_and_owned, match_scope, MatchCap, Residual};
use super::rider::Rider;
use super::sink::{finish_match_row, SinkProjection};

/// The pattern-0→pattern-1 boundary: the second pattern's turn in the loop
/// is where the hub join is tried, with the loop's own pattern-0 rows as
/// side A.
const HUB_JOIN_BOUNDARY: usize = 1;

/// Which operator took one `MATCH` clause down the ladder — the one
/// operator-state vocabulary (LABS-1117). The two facts the dispatcher
/// records project from this single value: [`MatchOperator::BatchChain`]
/// is the ADR-0468 `batched` fact, and [`MatchOperator::Rung`] carries
/// the clause's `KernelRung` (the walker included). The ladder returns
/// it, so a nested evaluation cannot contribute or overwrite one.
#[derive(Clone, Copy)]
pub(crate) enum MatchOperator {
    /// ADR-0468 (LABS-359): the batch scan/filter/project chain over
    /// `Chunk`.
    BatchChain,
    /// The traversal rung that served the clause: a contracted kernel
    /// (ADR-0473), the frontier rung (ADR-0478), or the per-row walker
    /// (every decline's home).
    Rung(KernelRung),
}

/// The ladder's two non-row facts, one value the dispatcher carries to the
/// PROFILE tick: the operator that served the clause, and why the frontier
/// family did not (LABS-1437: the plan-time gate or the run-time decline).
/// Like the operator, the decline travels in the return value, so a nested
/// evaluation's ladder run cannot contribute or overwrite the enclosing
/// clause's.
#[derive(Clone, Copy)]
pub(crate) struct LadderFacts {
    pub(crate) operator: MatchOperator,
    pub(crate) frontier_decline: Option<FrontierDeclineReason>,
}

impl LadderFacts {
    /// A clause the per-row walker runs without the ladder (a `SEARCH`
    /// `MATCH`): the walker's rung, no frontier decline.
    pub(crate) fn walker() -> Self {
        LadderFacts {
            operator: MatchOperator::Rung(KernelRung::Walker),
            frontier_decline: None,
        }
    }
}

/// What the operator ladder returns: the clause's rows and the
/// [`LadderFacts`] that describe how they were produced.
pub(crate) struct LadderRun {
    pub(crate) rows: Vec<Row>,
    pub(crate) facts: LadderFacts,
}

/// The clause inputs the operator ladder reads, bundled so the ladder's
/// signature carries one value for the `MATCH` clause itself beside the
/// statement context (the cap, projection, suffix and fold).
#[derive(Clone, Copy)]
pub(crate) struct MatchClauseInputs<'a> {
    pub(crate) optional: bool,
    pub(crate) match_mode: MatchMode,
    pub(crate) patterns: &'a [PathPattern],
    pub(crate) where_clause: Option<&'a Expr>,
}

impl MatchOperator {
    /// Whether the operator hands the dispatch layer a finished,
    /// **uncharged** container (ADR-0463, LABS-1077): the batch chain and
    /// the contracted chain/hub-star kernels build the whole container
    /// before returning, so the dispatcher charges its rows at the
    /// landing — while the walker (`match_clause.rs`) and the frontier
    /// rung (`frontier_run.rs`) charge every row at their own emission
    /// points and arrive charged. The one spelling of the
    /// charge-ownership fact, spelled exhaustively — a later rung fails
    /// compilation here until its charge owner is decided, never
    /// inheriting a silent default.
    pub(crate) fn hands_dispatch_a_finished_container(&self) -> bool {
        match self {
            MatchOperator::BatchChain | MatchOperator::Rung(KernelRung::Chain { .. }) => true,
            // The self-charging rungs: their emission points charge
            // every row before it lands, so their containers arrive
            // already charged.
            MatchOperator::Rung(KernelRung::FrontierNfa)
            | MatchOperator::Rung(KernelRung::Walker) => false,
        }
    }
}

/// Run one `MATCH` clause the folds declined down the operator ladder:
/// the frontier family (ADR-0478) first, then the batch scan/filter/
/// project chain (ADR-0468), then the contracted kernels (ADR-0473),
/// then the per-row walker below — the first operator that takes the
/// clause owns it, and every decline falls through unchanged to the
/// walker. The frontier rung sits first on its own gate: it serves the
/// quantified shapes every rung below structurally declines, and its
/// answer-shape proof reads the statement's suffix (`suffix`) — the
/// capped and distinct-endpoint consumers ride plain caps and sink
/// projections the shared gate below excludes, so it cannot live behind
/// that gate. The two rungs below share one admission gate, computed
/// once: no cap and no sink projection, because a cap's and a sink's
/// semantics live in the walker. The plain limit cap is the gate's one
/// exception: it yields to a specialized operator for exactly the shapes
/// that operator proves, while the distinct and ordered caps never
/// yield. The batch chain takes the cap's want as its halt (LABS-1452):
/// it stops scanning once that many kept rows exist, so a `LIMIT` over a
/// scan reads one batch, not the graph; the contracted kernel takes
/// it as its rows-mode halt (LABS-990, ADR-0524) — the want rides, the
/// kernel's final collection stops at it, and a shape the kernel
/// declines keeps the cap at the walker, whose sink applies it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_match_operator_ladder(
    ctx: ExecCtx<'_>,
    mut rows: Vec<Row>,
    clause: MatchClauseInputs<'_>,
    mut cap: Option<MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    suffix: &[Clause],
    fold: Option<&dyn RowFold>,
    planned_strategy: Option<MatchStrategy>,
) -> Result<LadderRun> {
    let MatchClauseInputs {
        optional,
        match_mode,
        patterns,
        where_clause,
    } = clause;
    // A name an earlier clause bound to null matches nothing in any pattern
    // of this clause (REL8-2023 issue 34; `pattern_policies::binds_a_null`),
    // so a plain `MATCH` loses such a row here, before any rung — the
    // frontier rung runs ahead of the per-row walker, and its own `optional`
    // gate keeps the optional form out of every specialized rung, where the
    // walker's per-row pad emits the null-extended row.
    if !optional {
        rows.retain(|row| !binds_a_null_in_any(patterns, row));
    }

    // ADR-0737 / ADR-0749: partition join candidates once from the planner's strategy
    // into pre-frontier (when cost-based selection chose a join/WCOJ ahead of
    // FrontierNfa/kernels) and post-kernel fallback.
    let (pre_joins, post_joins) = join_schedule(planned_strategy);
    if !pre_joins.is_empty() {
        let reduce = build_match_reduce(
            ctx.params,
            patterns,
            where_clause,
            rows.len(),
            cap.as_ref(),
            projection,
            fold,
        );
        if let Some(rows) = try_join_ladder(
            pre_joins,
            ctx,
            &rows,
            clause,
            cap.as_mut(),
            projection,
            reduce.as_ref(),
            planned_strategy,
        )? {
            return Ok(LadderRun {
                rows,
                facts: LadderFacts {
                    operator: MatchOperator::Rung(KernelRung::Walker),
                    frontier_decline: None,
                },
            });
        }
    }
    // The frontier family's rung (ADR-0478): the quantified-path shapes
    // with a pair-shaped answer contract — the capped emission, the
    // distinct-endpoint answer — over the BFS that collapses the trail
    // enumeration. Every decline falls through to the ladder below with
    // the cap and projection untouched.
    let frontier_decline = match try_frontier_rows(
        ctx,
        &rows,
        optional,
        match_mode,
        patterns,
        where_clause,
        suffix,
        projection,
        fold,
    )? {
        FrontierRows::Served(rows) => {
            return Ok(LadderRun {
                rows,
                facts: LadderFacts {
                    operator: MatchOperator::Rung(KernelRung::FrontierNfa),
                    frontier_decline: None,
                },
            })
        }
        FrontierRows::Declined(reason) => reason,
    };
    // Batched correlated `EXISTS` / `NOT EXISTS` over a single-node `MATCH`
    // via 64-lane MS-BFS, streaming directly into `projection` / `fold`.
    {
        let mut batched_out = Vec::new();
        let mut batched_retained = ctx.graph.retain_bytes(0)?;
        if super::frontier::ms_bfs::try_match_exists_batch(
            ctx,
            &rows,
            optional,
            patterns,
            where_clause,
            cap.is_some(),
            projection,
            fold,
            |landed| {
                batched_retained.add_row(ctx.graph, landed.values())?;
                batched_out.push(landed);
                Ok(())
            },
        )? {
            Row::share_schemas(&mut batched_out);
            return Ok(LadderRun {
                rows: batched_out,
                facts: LadderFacts {
                    operator: MatchOperator::Rung(KernelRung::FrontierNfa),
                    frontier_decline,
                },
            });
        }
    }
    // The one cap classification both rungs below read: the plain cap's
    // want, `Some` only for a plain cap. The gate admits the clause on
    // it and the kernel rung passes it as the rows mode's halt — one
    // read, so the two ends cannot drift (the ordered and distinct caps
    // answer `None` and keep the walker with their semantics intact).
    let plain_want = cap.as_ref().and_then(MatchCap::plain_want);
    // A bare node scan under an id-ordered window belongs to the walker: its
    // start-node loop stops once the window is full, where a finished-
    // container rung would build a row for every candidate first.
    let id_ordered_scan = fold
        .is_some_and(|fold| is_id_ordered_node_scan(&rows, optional, patterns, where_clause, fold));
    let chain_eligible =
        (cap.is_none() || plain_want.is_some()) && projection.is_none() && !id_ordered_scan;
    // The two finished-container rungs share the gate, and the kernel is
    // tried only once the chain declined — one decision, so the second
    // rung cannot drift from the first. A plain cap's want rides as the
    // chain's halt (LABS-1452) and the kernel's rows-mode halt (LABS-990,
    // ADR-0524). A rung that returns a finished container hands its rows
    // to the fold (when one rides) right here, so the clause still
    // collects nothing.
    let finished = if chain_eligible {
        match try_scan_filter_batch(
            ctx,
            &rows,
            optional,
            match_mode,
            patterns,
            where_clause,
            plain_want,
        )? {
            Some(rows) => Some((rows, MatchOperator::BatchChain)),
            None => kernels::try_match_kernel(
                ctx,
                &rows,
                optional,
                match_mode,
                patterns,
                where_clause,
                plain_want,
            )?
            .map(|(rows, rung)| (rows, MatchOperator::Rung(rung))),
        }
    } else {
        None
    };
    if let Some((rows, operator)) = finished {
        let Some(fold) = fold else {
            return Ok(LadderRun {
                rows,
                facts: LadderFacts {
                    operator,
                    frontier_decline,
                },
            });
        };
        fold.offer_container(ctx.graph, rows)?;
        return Ok(LadderRun {
            rows: Vec::new(),
            facts: LadderFacts {
                operator,
                frontier_decline,
            },
        });
    }
    let reduce = build_match_reduce(
        ctx.params,
        patterns,
        where_clause,
        rows.len(),
        cap.as_ref(),
        projection,
        fold,
    );
    if let Some(rows) = try_join_ladder(
        post_joins,
        ctx,
        &rows,
        clause,
        cap.as_mut(),
        projection,
        reduce.as_ref(),
        planned_strategy,
    )? {
        return Ok(LadderRun {
            rows,
            facts: LadderFacts {
                operator: MatchOperator::Rung(KernelRung::Walker),
                frontier_decline,
            },
        });
    }
    // Every rung above declined: the walker is this clause's rung, and
    // the ladder's return value carries it (LABS-1117).
    Ok(LadderRun {
        rows: match_clause(
            ctx,
            rows,
            optional,
            match_mode,
            patterns,
            where_clause,
            cap.as_mut(),
            projection,
            fold,
        )?,
        facts: LadderFacts {
            operator: MatchOperator::Rung(KernelRung::Walker),
            frontier_decline,
        },
    })
}

#[derive(Clone, Copy)]
enum JoinCandidate {
    CrossClause,
    JunctionSplit,
    WcojIntersect,
}

fn join_schedule(
    planned: Option<MatchStrategy>,
) -> (&'static [JoinCandidate], &'static [JoinCandidate]) {
    const CROSS: &[JoinCandidate] = &[JoinCandidate::CrossClause];
    const JUNCTION: &[JoinCandidate] = &[JoinCandidate::JunctionSplit];
    const WCOJ: &[JoinCandidate] = &[JoinCandidate::WcojIntersect];
    const BOTH: &[JoinCandidate] = &[JoinCandidate::CrossClause, JoinCandidate::JunctionSplit];
    match planned {
        Some(MatchStrategy::HashJoinJunctionSplit) => (JUNCTION, CROSS),
        Some(MatchStrategy::HashJoinCrossClause) => (CROSS, JUNCTION),
        Some(MatchStrategy::WcojIntersect) => (WCOJ, BOTH),
        _ => (&[], BOTH),
    }
}

fn build_match_reduce<'a>(
    params: &'a std::collections::BTreeMap<String, relate_core::Value>,
    patterns: &'a [PathPattern],
    where_clause: Option<&'a Expr>,
    input_rows: usize,
    cap: Option<&MatchCap<'_>>,
    projection: Option<&'a SinkProjection<'a>>,
    fold: Option<&'a dyn RowFold>,
) -> Option<MatchReduce<'a>> {
    let sink_filters = super::match_cap::sink_filters_clause(projection, cap, where_clause);
    (sink_filters || fold.is_some()).then_some(MatchReduce {
        sink: ReduceSink::select(projection, fold),
        patterns,
        where_clause,
        params,
        single_input: input_rows == 1,
    })
}

#[allow(clippy::too_many_arguments)]
fn try_join_ladder(
    candidates: &[JoinCandidate],
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    mut cap: Option<&mut MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
    planned_strategy: Option<MatchStrategy>,
) -> Result<Option<Vec<Row>>> {
    for &candidate in candidates {
        let hit = match candidate {
            JoinCandidate::CrossClause => super::hash_join_cross::try_cross_clause_hash_join(
                ctx,
                rows,
                clause,
                cap.as_deref_mut(),
                projection,
                reduce,
                planned_strategy,
            )?,
            JoinCandidate::JunctionSplit => super::hash_join_varlen::try_junction_split_hash_join(
                ctx,
                rows,
                clause,
                cap.as_deref_mut(),
                projection,
                reduce,
                planned_strategy,
            )?,
            JoinCandidate::WcojIntersect => {
                let mut out = Vec::new();
                let mut charge = ctx.graph.retain_bytes(0)?;
                let engaged = super::join::intersect::try_wcoj_intersect(
                    ctx,
                    rows,
                    clause,
                    cap.as_deref_mut(),
                    reduce,
                    planned_strategy,
                    |finished| {
                        charge.add_row(ctx.graph, finished.values())?;
                        out.push(finished);
                        Ok(std::ops::ControlFlow::Continue(()))
                    },
                )?;
                engaged.then_some(out)
            }
        };
        if let Some(out) = hit {
            return Ok(Some(out));
        }
    }
    Ok(None)
}

/// Whether the clause is one node scan over one input row that `fold`
/// consumes as a top-k window ordered ascending by that node's id: the shape
/// whose answer is the first `keep` rows of an id-ascending scan
/// ([`is_bare_node_scan_of`] owns what a scan the walker may stop is).
fn is_id_ordered_node_scan(
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    fold: &dyn RowFold,
) -> bool {
    let ([_], false, [path]) = (rows, optional, patterns) else {
        return false;
    };
    path.nodes
        .first()
        .and_then(|node| node.variable.as_ref())
        .is_some_and(|var| {
            is_bare_node_scan_of(patterns, where_clause, var) && fold.is_id_ordered_window(var)
        })
}

/// The dispatch layer's finished-container charge (ADR-0463, LABS-781):
/// the one bulk spelling every site that lands a finished container reads
/// — the SEARCH arm (its walker runs are per-candidate, so the
/// clause-level container is only whole — and only chargeable — at this
/// landing, and that arm charges it itself), the dispatcher's ladder arm
/// for the operators whose containers arrive uncharged (the ownership
/// predicate's `true` arms; the walker and the frontier rung charge at
/// their own emission points and arrive charged), and the ladder itself
/// for a rung's container headed to a [`RowFold`] that asks for the charge.
/// The refusal fires at ~the cap with the crossing row's honest figure.
pub(crate) fn charge_finished_container(graph: &ExecGraph<'_>, rows: &[Row]) -> Result<()> {
    let mut retained = graph.retain_bytes(0)?;
    for row in rows {
        retained.add_row(graph, row.values())?;
    }
    Ok(())
}

/// The one charge-then-fold for a fold that asks for a rung container's
/// retention: the container is held whole while it is folded, so the cap
/// sees it first. Every such fold spells its `offer_container` through this
/// helper (the stage chain and both bounded sinks), and a fold that does
/// not ask — the aggregation — keeps the default row-by-row fold.
pub(crate) fn charge_and_fold(
    fold: &dyn RowFold,
    graph: &ExecGraph<'_>,
    rows: Vec<Row>,
) -> Result<()> {
    charge_finished_container(graph, &rows)?;
    rows.into_iter().try_for_each(|row| fold.offer(graph, row))
}

/// Per-driving-row emission tracker for streaming `OPTIONAL MATCH`: wraps
/// `fold` so the walker knows whether the current driving row emitted at
/// least one matched row into the consumer, and pads with pattern nulls
/// when `optional && !emitted`.
struct TrackedFold<'a> {
    inner: &'a dyn RowFold,
    emitted: Cell<bool>,
}

impl RowFold for TrackedFold<'_> {
    fn offer(&self, graph: &ExecGraph<'_>, row: Row) -> Result<()> {
        self.emitted.set(true);
        self.inner.offer(graph, row)
    }

    fn is_id_ordered_window(&self, var: &SmallName) -> bool {
        self.inner.is_id_ordered_window(var)
    }

    fn id_order_saturated(&self, var: &SmallName) -> bool {
        self.inner.id_order_saturated(var)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn match_clause(
    ctx: ExecCtx<'_>,
    rows: Vec<Row>,
    optional: bool,
    match_mode: MatchMode,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    mut cap: Option<&mut MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    fold: Option<&dyn RowFold>,
) -> Result<Vec<Row>> {
    let ExecCtx { graph, params, .. } = ctx;
    let mut out = Vec::new();
    // ADR-0463 (LABS-781, OPLANE_REQ-00345609): the walker's output
    // container is a retaining container — each row charges the
    // expression budget through the one `add_row` spelling as it
    // lands, ahead of the landing. The frontier row rung charges its
    // own emission points the same way (frontier_run.rs); the batch
    // chain and the contracted kernels hand the dispatch layer a
    // finished container, which charges there (see dispatch.rs).
    let mut out_retained = graph.retain_bytes(0)?;
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    // The clause filter runs in the walk's sink — once per row, ahead
    // of any cap's count — when the sink projects, and when a cap rides
    // a `WHERE`-bearing walk (LABS-853). The placement is the cap
    // module's one policy (`sink_filters_clause`), not a local boolean:
    // the plain cap's count is exact only because the two ends agree.
    let sink_filters =
        super::match_cap::sink_filters_clause(projection, cap.as_deref(), where_clause);
    let tracked = fold.map(|inner| TrackedFold {
        inner,
        emitted: Cell::new(false),
    });
    let active_fold: Option<&dyn RowFold> = tracked.as_ref().map(|t| t as &dyn RowFold);

    // A fold takes the rows after the same checks, so it rides the reduce
    // whether or not the sink projects.
    let reduce = (sink_filters || active_fold.is_some()).then_some(MatchReduce {
        sink: ReduceSink::select(projection, active_fold),
        patterns,
        where_clause,
        params,
        single_input: rows.len() == 1,
    });
    // LABS-801: the patterns' resolved filters, built once per clause
    // evaluation, not per row — each pattern carries its tier state too,
    // which the shortest-path route shares between rows (its reach cache).
    // The graph is read-only for the whole loop.
    let resolved = ResolvedPatterns::resolve(graph, patterns, match_mode);
    let batch_exists = reduce
        .is_none()
        .then(|| super::frontier::ms_bfs::prepare_batch_exists(ctx, where_clause))
        .flatten();

    for row in rows {
        graph.cancel_tick()?;
        if cap.as_ref().is_some_and(|c| c.full()) {
            break;
        }
        if let Some(tracked) = &tracked {
            tracked.emitted.set(false);
        }
        let scope = match_scope(graph, &row, patterns);
        let residual = Residual {
            conjuncts: &conjuncts,
            scope: &scope,
        };
        // A name an earlier clause bound to null matches nothing
        // (REL8-2023 issue 34; `pattern_policies::binds_a_null`): the row is
        // answered with no match here, at the walker's own per-row entry —
        // where a clause-produced row is the only thing in hand — so the
        // `OPTIONAL` pad below emits its null-extended row and a plain
        // clause drops it. Deliberately not in the per-path fork: an
        // enclosing quantification's predicate hands that fork a row that
        // already carries its own element names as null placeholders
        // (ADR-0335 §5), which are not clause bindings.
        let mut matched = if binds_a_null_in_any(patterns, &row) {
            Vec::new()
        } else {
            match_paths(
                ctx,
                &resolved,
                match_mode,
                row.clone(),
                &residual,
                cap.as_deref_mut(),
                reduce.as_ref(),
            )?
        };
        // A reduce already applied the inline predicates, the WHERE, and
        // any projection in the sink.
        if reduce.is_none() {
            let mut filtered = Vec::new();
            let used_batch = match batch_exists.as_ref() {
                Some(prepared) => super::frontier::ms_bfs::try_filter_rows_exists_batch(
                    ctx,
                    patterns,
                    prepared,
                    &mut matched,
                    |candidate| {
                        filtered.push(candidate);
                        Ok(())
                    },
                )?,
                None => false,
            };
            if !used_batch {
                filtered.reserve(matched.len());
                for candidate in matched {
                    if candidate_passes(graph, patterns, where_clause, &candidate, params)? {
                        filtered.push(candidate);
                    }
                }
            }
            matched = filtered;
        }
        // When streaming into a fold, matched rows were already offered inside
        // `match_paths` (without sink projection); an unmatched OPTIONAL row is
        // null-bound and offered directly here so no row is held.
        if let Some(tracked) = &tracked {
            debug_assert!(
                projection.is_none(),
                "folded MATCH/OPTIONAL MATCH offers raw rows without a sink projection"
            );
            if optional && !tracked.emitted.get() {
                let mut r = row;
                bind_pattern_nulls(&mut r, patterns);
                tracked.inner.offer(graph, r)?;
            }
            continue;
        }
        // Pick the rows first, land them once: the unmatched OPTIONAL
        // row (null-bound, projected when the clause carries a
        // projection) or the matched rows.
        let landing = if matched.is_empty() && optional {
            let mut r = row;
            bind_pattern_nulls(&mut r, patterns);
            vec![match projection {
                Some(projection) => finish_match_row(graph, &r, projection, params)?,
                None => r,
            }]
        } else {
            matched
        };
        for landed in landing {
            out_retained.add_row(graph, landed.values())?;
            out.push(landed);
        }
    }
    Row::share_schemas(&mut out);
    Ok(out)
}

pub(crate) fn bind_pattern_nulls(row: &mut Row, patterns: &[PathPattern]) {
    // The pattern-bound names, collected through the scope walk's
    // callback vocabulary (owned — the callback's reference is
    // higher-ranked, so it cannot escape into a borrowed list) into the
    // one list the rung build reads.
    let mut bound_names: Vec<String> = Vec::new();
    for pattern in patterns {
        super::scope::for_each_pattern_bound_name(pattern, &mut |name| {
            bound_names.push(name.to_string());
        });
    }
    // The null-binding rung: this row's schema plus every pattern-bound
    // name it does not already hold, in the canonical bound-name walk's
    // order — built through the one per-row rung constructor
    // ([`RowRung::past`], its own append accounting, never a hand-built
    // row-keys list), stamped with one null per appended name. A name
    // the row already binds keeps its value.
    let rung = RowRung::past(row, bound_names.iter().map(|name| Some(name.as_str())));
    row.stamp_nulls(&rung);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn match_paths(
    ctx: ExecCtx<'_>,
    resolved: &ResolvedPatterns<'_>,
    match_mode: MatchMode,
    row: Row,
    residual: &Residual<'_>,
    mut cap: Option<&mut MatchCap<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Vec<Row>> {
    // LABS-348: the base row, kept for the pattern-0→pattern-1
    // boundary's hub-join attempt below — the join's shape gate reads
    // the incoming row's bindings and its side-B enumeration seeds from
    // it. The join is the two-pattern comma join and declines at its
    // first check unless `patterns.len() == 2`, so that one width gates
    // both this keep-alive clone and the boundary call: a single-pattern
    // match (the common shape) and a three-pattern clause pay no clone
    // for a join that cannot engage.
    let patterns = resolved.paths();
    let hub_join = patterns.len() == 2;
    let base = hub_join.then(|| row.clone());
    let mut current = vec![(row, UsedSet::default())];
    let account = relate_core::tokens::workspace_accounting();
    let mut batch = relate_core::tokens::WorkspaceCharge::retain_with(|| {
        crate::workspace::binding_bytes(&current)
    })?;
    let last = patterns.len().saturating_sub(1);
    for (pi, (p, filters)) in resolved.iter().enumerate() {
        // LABS-348: at the pattern-0→pattern-1 boundary, try the hub
        // join — the two-pattern comma join through one shared hub
        // intersects at the hub instead of re-expanding pattern 1 for
        // every pattern-0 row (the nested loop re-applies the side
        // filter per row: the measured adversarial shape paid 25M store
        // touches for 250k result rows). `current` here is this loop's
        // own pattern-0 output — exactly the plain-side rows the join's
        // former private enumeration produced (same base row, same
        // fresh used-set, same residual, no cap or reduce riding a
        // non-last pattern, the set carried) — so a decline falls
        // through to the nested loop below already holding them: the
        // old Seeded/DeclinedWithoutSeed handshake is true by
        // construction. `base` is Some exactly when `hub_join` holds
        // (the guard above), the same fact the join's own first check
        // reads.
        if let (HUB_JOIN_BOUNDARY, Some(base)) = (pi, base.as_ref()) {
            if let Some(out) = hash_join_answer(
                ctx,
                patterns,
                match_mode,
                base,
                &current,
                residual,
                reduce,
                cap.as_deref_mut(),
            )? {
                return Ok(out);
            }
        }
        let mut next = Vec::new();
        let mut next_charge = relate_core::tokens::WorkspaceCharge::empty();
        let mut next_meter = crate::workspace::BindingMeter::default();
        // Draining `current` keeps its allocation until the loop ends.
        // `batch` stays reserved across that overlap and is released when
        // `next_charge` replaces it, after `current` has been dropped.
        let last_pat = pi == last;
        // The tail is pattern-level, not row-level: decided once per
        // pattern, here where its values are decided (F-1-11) — the last
        // pattern finishes its rows (the reduce when the clause sink
        // projects here, the used-rel carry dropped), every earlier
        // pattern carries its used-set forward.
        let tail = if last_pat {
            MatchTail::Finish { reduce }
        } else if p.is_shortest_path_function {
            MatchTail::Restore
        } else {
            MatchTail::Carry
        };
        // The shortest-path function's used-set restore is pattern-level,
        // like the tail (F-1-11): only patterns before the last restore
        // the entering row's set, so the predicate is decided once per
        // pattern and the common case clones nothing per row. The tail
        // carries it too (`MatchTail::Restore`), the one spelling of the
        // carry-restore-or-drop decision ([`MatchTail::store_row`]'s),
        // never a second `!last_pat` encoding kept in hand-in-sync.
        let keep_used = matches!(tail, MatchTail::Restore);
        // LABS-801: the pattern's rel-type filters arrive resolved with
        // it, from the caller's widest loop.
        for (r, used) in current {
            ctx.graph.cancel_tick()?;
            if last_pat && cap.as_ref().is_some_and(|c| c.full()) {
                break;
            }
            let prior_used = keep_used.then(|| used.clone());
            let seed_used =
                if match_mode == MatchMode::RepeatableElements || p.is_shortest_path_function {
                    UsedSet::default()
                } else {
                    used
                };
            let mut matched = {
                // The last pattern owns the cap/reduce and finishes its
                // rows (the used-rel carry dropped); every earlier pattern
                // carries `used` forward. The tail is decided once per
                // pattern (see the hoist above); only the cap's reborrow
                // is per-row.
                let mut rider = if last_pat {
                    cap.as_deref_mut().map(Rider::Cap)
                } else {
                    None
                };
                match_one_path(
                    ctx,
                    p,
                    filters,
                    r,
                    seed_used,
                    match_mode,
                    residual,
                    rider.as_mut(),
                    tail,
                )?
            };
            if let Some(prior_used) = &prior_used {
                for (_, used) in &mut matched {
                    *used = prior_used.clone();
                }
            }
            if account {
                for (row, used) in &matched {
                    next_meter.push(row, used.len());
                }
                next_charge.resize(next_meter.bytes)?;
                relate_core::tokens::peak_hold(relate_core::tokens::peak_families::EXPAND);
            }
            next.extend(matched);
        }
        if match_mode == MatchMode::RepeatableElements {
            for (_, used) in &mut next {
                used.clear();
            }
            if account {
                next_charge.resize_with(|| crate::workspace::binding_bytes(&next))?;
                relate_core::tokens::peak_hold(relate_core::tokens::peak_families::EXPAND);
            }
        }
        current = next;
        batch = next_charge;
        if current.is_empty() {
            return Ok(Vec::new());
        }
    }
    drop(batch);
    Ok(current.into_iter().map(|(r, _)| r).collect())
}
