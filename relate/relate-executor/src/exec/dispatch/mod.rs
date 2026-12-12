//! Clause dispatchers: `run_clauses` (write path) and
//! `execute_part_read_seeded` (read path).

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::Clause;

use crate::consumer::StreamSink;
use crate::ctx::{ExecCtx, PartStrategies, QueryCtx};
use crate::graph::QueryStats;
use crate::metrics::{ParkedRecord, PlanMetricsSite};
use crate::overlay::ExecGraph;
use crate::row::Row;

mod handoff;
mod pre_loop;
pub(crate) mod read_parts;
mod zero_row;

use handoff::{
    call_product_parks, defer_produced, drain_across_boundary, park_and_defer, projection_follows,
    write_and_defer, ClauseFootprint,
};
use pre_loop::run_generator_batches;
use zero_row::ZeroRowSkipPlan;

use super::aggregate::Aggregation;
use super::batch_tail::generator_seeded_tail;
use super::call::{
    call_subquery_feed_over, eval_conditional_grouped_into, eval_conditional_into,
    exec_call_in_transactions, exec_call_subquery, SubquerySpec,
};
use super::catalog::{catalog_result, execute_catalog};
use super::catalog_show::show_indexes_result;
use super::classification::ProjectionFields;
use super::clause_arms::{create_from_stream, exec_delete, exec_merge, exec_remove, exec_set};
use super::conditional_branches::ConditionalBranches;
use super::ddl::{exec_create_index, exec_drop_index};
use super::feed::RowStream;
use super::foreach::exec_foreach;
use super::ladder_facts::LadderFacts;
use super::load_csv::{exec_load_csv, load_csv_feed, LoadCsvSpec};
use super::match_arm::exec_match_arm;
use super::match_chain::ClassSlots;
use super::procedures::{exec_call_clause, CallClauseOut, CallPipeline, CallSpec};
use super::profile_tick::{finish_parked_feed, profile_tick, record_fused_clauses, ProfileTick};
use super::project::{
    classed, project_rows, return_result, stream_terminal_return, stream_with,
    streams_mapping_with, ProjectionInput, RowSource, TerminalProjection,
};
use super::scope::{scope_names_before_call, ExecScope, Scope};
use super::stats_short_circuit::stats_short_circuit;
use super::unwind::unwind_feed;
use super::{QueryResult, RowFeed};

/// Read/write mode for the unified clause dispatcher. Both clause loops —
/// the write-capable [`run_clauses`] and the read-only
/// [`read_parts::execute_part_read_seeded`] — are the same loop over the
/// same `Clause` arms; the mode only decides whether write clauses run or
/// are rejected and which stats a `RETURN` reports. Clause-independent
/// concerns (the loop-top cancellation check, per-clause dispatch) live in
/// exactly one place: [`run_clause_loop`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClauseMode {
    Read,
    Write,
}

impl ClauseMode {
    fn is_read(self) -> bool {
        matches!(self, ClauseMode::Read)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        profile,
        scope,
        Terminal::Land,
        strategies,
    )
}

/// The subquery-body variant of [`run_clauses`]: `scope` carries the
/// bindings an importing subquery (`CALL (vars) { … }`, `CALL(*) { … }`,
/// an expression subquery) keeps visible for the whole body — an
/// [`ExecScope`], so VALUE definitions surrounding or inside the body ride
/// the same channel, their names and star exclusion beside the bindings.
/// Cypher does not let a body `WITH` drop them, and the value is constant
/// across the body's rows, so the clause loop re-attaches a missing scope
/// binding after every `WITH` projection (`carry_scope_bindings`).
/// Threading the items through the `WITH` instead would make an injected
/// import a grouping key, which loses the keyless aggregation's identity
/// row over an emptied input.
pub(crate) fn run_nested_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    scope: Scope<'_>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    graph.nested_evals().tick()?;
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        None,
        scope,
        Terminal::Land,
        None,
    )
}

/// Where a clause loop's terminal `RETURN` delivers (ADR-0682): landed into
/// the part's rows, or handed batch by batch to the statement's consumer.
/// `Stream` is constructed only by
/// [`read_parts::execute_part_read_streamed`], over a part
/// [`read_parts::streamable_part`] admitted, with no PROFILE site and no
/// enclosing scope — so the loop's remaining question is the per-run one:
/// whether the RETURN's input can take the per-batch form.
pub(super) enum Terminal<'s, 'a> {
    Land,
    Stream(&'s mut StreamSink<'a>),
}

#[allow(clippy::too_many_arguments)]
fn run_clauses_mode(
    graph: &ExecGraph<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    terminal: Terminal<'_, '_>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let scope = if scope.is_empty() { Scope::None } else { scope };
    let value_consts = scope.value_consts_row();
    let ctx = ExecCtx::new(graph, params)
        .with_principal(qctx.principal)
        .with_strategies(strategies)
        .with_scope_consts(&value_consts);
    if profile.is_none() {
        if let Some(result) = stats_short_circuit(ctx, clauses, &rows, scope)? {
            return Ok((Vec::new(), Some(result)));
        }
        if let Some(head) = generator_seeded_tail(clauses) {
            return run_generator_batches(mode, ctx.at_clause_offset(1), head, rows, qctx, scope);
        }
    }
    run_clause_loop(ctx, mode, clauses, rows, qctx, profile, scope, terminal)
}

/// Per-iteration clause-dispatch frame: the clause index, the incoming
/// [`RowSource`] taken from the loop, the bundled PROFILE tick and parked
/// record, the extra-clause skip count from `MATCH` fast paths, and the
/// operator ladder's PROFILE facts. Constructed at iteration entry by
/// [`ClauseFrame::begin`] and closed at iteration exit by
/// [`ClauseFrame::finish`].
struct ClauseFrame<'a> {
    index: usize,
    rows_from: RowSource,
    metrics_tick: Option<ProfileTick<'a>>,
    record: Option<ParkedRecord<'a>>,
    skip: usize,
    ladder: Option<LadderFacts>,
}

impl<'a> ClauseFrame<'a> {
    /// Open one iteration's frame: snapshot the incoming [`RowSource`] (and
    /// reset the loop slot to `Bindings`) and arm the bundled PROFILE tick
    /// and parked record once for this clause (ADR-0344 phase 2).
    fn begin(
        graph: &'a ExecGraph<'_>,
        profile: Option<PlanMetricsSite<'a>>,
        index: usize,
        rows_source: &mut RowSource,
    ) -> Self {
        Self {
            index,
            rows_from: std::mem::replace(rows_source, RowSource::Bindings),
            metrics_tick: profile.map(|site| profile_tick(graph, site)),
            record: profile.map(|site| ParkedRecord::at(site, index)),
            skip: 0,
            ladder: None,
        }
    }

    /// Close one iteration's frame: advance the working scope across every
    /// `WITH` consumed by this clause (plus whatever a `MATCH` fast path or
    /// zero-row barrier short-circuit skipped), record the clause's PROFILE
    /// metrics if its tick was not deferred or stamped by a range skip, and
    /// return the next clause index.
    fn finish(
        self,
        graph: &ExecGraph<'_>,
        clauses: &[Clause],
        scope: &mut Option<ExecScope>,
        stream: &RowStream<'_>,
    ) -> usize {
        if let Some(scope) = scope.as_mut() {
            for clause in &clauses[self.index..=self.index + self.skip] {
                if let Clause::With { items, .. } = clause {
                    scope.advance_for_with(graph, items);
                }
            }
        }
        if let Some(tick) = self.metrics_tick {
            tick.record(self.index, stream.probe(), self.ladder);
        }
        self.index + 1 + self.skip
    }
}

/// Loop-carried state for [`run_clause_loop`]: the statement's context,
/// clauses, projection classification slots, working [`ExecScope`],
/// terminal sink, and inter-clause handoff slots (`last_result`,
/// `rows_source`, `folded`). Holding these together keeps [`Self::dispatch_clause`]
/// focused on the per-clause arms without repeating the loop invariants.
struct ClauseLoop<'a, 's, 't> {
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    qctx: QueryCtx<'a>,
    profile: Option<PlanMetricsSite<'a>>,
    slots: &'a ClassSlots<'a>,
    /// The owned working copy: present only while VALUE definitions are in
    /// force (the WITH-boundary advance rewrites it); the other scope forms
    /// borrow [`Self::base_scope`].
    working: Option<ExecScope>,
    base_scope: Scope<'a>,
    last_result: Option<QueryResult>,
    /// Set to `SinkProjected` when the clause just run left the next
    /// projection's columns already evaluated in its rows (the match sink,
    /// which only ever feeds the clause immediately after it) and read by
    /// that projection one iteration later.
    rows_source: RowSource,
    /// The aggregation a streamed `MATCH` already folded its rows into: not
    /// a row stream, so it has its own slot, filled only when the match
    /// sink answers with a fold.
    folded: Option<Aggregation<'a>>,
    terminal: Terminal<'s, 't>,
}

#[allow(clippy::too_many_arguments)]
/// The clause loop itself, shared by every entry: the two dispatcher
/// modes ([`run_clauses_mode`]) and the ADR-0641 batch-major driver
/// ([`run_generator_batches`]) all run their clauses through this one
/// loop, so the loop-top cancellation check, the eager clause boundary
/// (ADR-0793), per-clause dispatch and the shared clause-exit tail live
/// in exactly one place. The loop takes the statement's `ctx` whole —
/// graph and params are its fields, so no entry re-spells them — and
/// owns the one working [`ExecScope`] its clauses run under: seeded from
/// the entry's scope, its star exclusion advanced once per consumed
/// `WITH` at the loop tail ([`ExecScope::advance_for_with`], which
/// re-publishes the graph's active value frame in the same operation),
/// and passed whole to every arm — an importing subquery's or VALUE
/// definitions' bindings re-attached after every `WITH` and the
/// exclusion kept current as the clauses advance.
pub(super) fn run_clause_loop(
    ctx: ExecCtx<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    terminal: Terminal<'_, '_>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    // `run_clauses_mode` already normalized empty scopes to `Scope::None`.
    let working = scope.values().cloned();
    let _value_guard = scope.publish(ctx.graph);
    // `slots` outlives `state.folded`, which borrows the projection class
    // cached inside it.
    let slots = ClassSlots::for_part(clauses.len());
    let mut state = ClauseLoop {
        ctx,
        clauses,
        qctx,
        profile,
        slots: &slots,
        working,
        base_scope: scope,
        last_result: None,
        rows_source: RowSource::Bindings,
        folded: None,
        terminal,
    };
    // The one input the clause arms are threaded with (ADR-0660). The held
    // container is the common producer form: each arm drains it through the
    // batch protocol and hands its output back as the next stream — or
    // parks a fused generator in this same slot.
    let skip_plan = ZeroRowSkipPlan::compute(ctx, clauses);
    let mut stream = RowStream::held(rows);
    let mut clause_i = 0;
    while clause_i < clauses.len() {
        ctx.graph.check_cancelled()?;
        let skip_target = skip_plan.target(clause_i);
        if mode.is_read() {
            let step_end = skip_target.unwrap_or(clause_i + 1);
            for clause in &clauses[clause_i..step_end] {
                if let Some(reason) = super::read_path_rejection(clause) {
                    return Err(Error::semantic(reason));
                }
            }
        }
        let mut frame = ClauseFrame::begin(ctx.graph, profile, clause_i, &mut state.rows_source);
        // REL8-3150: a pure read-only prefix feeding a provably empty page
        // (`LIMIT 0`) emits no observable rows. Route the skipped prefix
        // through the same `ClauseFrame` so `rows_source`, working scope,
        // PROFILE entries, and clause advancement go through one transition.
        if let Some(target_i) = skip_target {
            stream = state.skip_to_barrier(stream, &mut frame, target_i)?;
        } else {
            let clause = &clauses[clause_i];
            let footprint = ClauseFootprint::of(clause);
            stream = drain_across_boundary(stream, &footprint)?;
            stream = state.dispatch_clause(clause, stream, &mut frame)?;
            // The next clause's conflict test — and the drain that hands the
            // part's rows back, which settles them — read what pulling the
            // stream still runs.
            stream.note_pending(|| footprint.get(), ctx.graph);
        }
        clause_i = frame.finish(ctx.graph, clauses, &mut state.working, &stream);
    }
    Ok((stream.drain()?, state.last_result))
}

/// The scope the current clause runs under: the owned working copy when
/// VALUE definitions are in force, else the entry's borrowed form. A free
/// function over the two fields so the borrow stays disjoint from the
/// loop's other mutable state.
fn current_scope<'s>(working: &'s Option<ExecScope>, base: Scope<'s>) -> Scope<'s> {
    match working {
        Some(working) => Scope::Values(working),
        None => base,
    }
}

impl<'a> ClauseLoop<'a, '_, '_> {
    /// Skip a provably empty read-only prefix `self.clauses[frame.index..target]`:
    /// complete any pending upstream stream, clear any folded aggregation,
    /// stamp zero-work PROFILE entries for the skipped range, and advance
    /// `frame.skip` so [`ClauseFrame::finish`] advances the working scope and
    /// lands the loop on `target` through the one inter-clause transition.
    fn skip_to_barrier(
        &mut self,
        mut stream: RowStream<'a>,
        frame: &mut ClauseFrame<'a>,
        target: usize,
    ) -> Result<RowStream<'a>> {
        debug_assert!(target > frame.index);
        stream.stop()?;
        self.folded = None;
        frame.metrics_tick = None;
        if let Some(site) = self.profile {
            record_fused_clauses(site, frame.index, target - 1, Some(0), 0);
        }
        frame.skip = target - frame.index - 1;
        Ok(RowStream::empty())
    }

    /// Dispatch one clause against the loop's stream and frame, returning
    /// the output stream for the next clause.
    fn dispatch_clause(
        &mut self,
        clause: &'a Clause,
        mut stream: RowStream<'a>,
        frame: &mut ClauseFrame<'a>,
    ) -> Result<RowStream<'a>> {
        let ctx = self.ctx;
        let graph = ctx.graph;
        let params = ctx.params;
        let clauses = self.clauses;
        let qctx = self.qctx;
        let i = frame.index;
        let record = frame.record.take();
        let rows_from = frame.rows_from;
        let metrics_tick = &mut frame.metrics_tick;
        Ok(match clause {
            Clause::Catalog(command) => {
                let rows = execute_catalog(graph, command, stream.drain()?, params, qctx)?;
                // Only row-producing catalog commands (the SHOW family and
                // TERMINATE TRANSACTIONS) project their rows — `catalog_result`
                // returns `None` for schema/admin DDL, leaving `last_result`
                // unset so the part finishes with zero rows and zero columns.
                if i + 1 == clauses.len() {
                    self.last_result = catalog_result(graph, &rows, command);
                }
                RowStream::held(rows)
            }
            Clause::Create { patterns } => {
                // The input policy (whole-input hold vs the barrier) lives
                // in the create arm, beside the hoisting that needs it; the
                // arm's own stream reports the clause's rows.
                defer_produced(
                    create_from_stream(graph, stream, patterns, params, record)?,
                    metrics_tick,
                )
            }
            Clause::CreateIndex {
                name,
                if_not_exists,
                label,
                property,
            } => {
                exec_create_index(graph, name.as_deref(), *if_not_exists, label, property)?;
                stream
            }
            Clause::DropIndex { if_exists, target } => {
                exec_drop_index(graph, *if_exists, target)?;
                stream
            }
            Clause::ShowIndexes => {
                self.last_result = Some(show_indexes_result(graph)?);
                // A terminal that answers the part directly walks no rows:
                // the input stream stops here.
                stream.stop()?;
                stream
            }
            Clause::Finish => {
                self.last_result = Some(QueryResult::intermediate(
                    Vec::new(),
                    Vec::new(),
                    QueryStats::default(),
                ));
                stream.stop()?;
                stream
            }
            // The same parking as a streamed `UNWIND`: a `LOAD CSV` whose
            // follower is a projection has its generator parked and the
            // consumer pulls one row per record, so neither the records nor
            // the rows are ever held (ADR-0555).
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } if projection_follows(clauses.get(i + 1)) => {
                let spec = LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                };
                park_and_defer(load_csv_feed(ctx, stream, spec, record)?, metrics_tick)
            }
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } => RowStream::held(exec_load_csv(
                ctx,
                stream.drain()?,
                LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                },
            )?),
            // The `CALL { … }` product as the feed spine's one driver
            // (ADR-0555): `IN TRANSACTIONS` owns its batching and commits
            // and emits its batches as its own stream (ADR-0660's `retain`
            // disposition); otherwise a projection follower
            // parks the product — the consumer pulls one merged row at a
            // time, so peak memory is one outer row's body result, not the
            // input count times it — and every other consumer holds it
            // charged (ADR-0463).
            Clause::CallSubquery {
                query,
                optional,
                scope,
                in_transactions,
                ..
            } => {
                let spec = SubquerySpec {
                    query,
                    optional: *optional,
                    scope,
                };
                if let Some(tx) = in_transactions.as_ref() {
                    let out =
                        exec_call_in_transactions(graph, stream, spec, tx, params, qctx, record)?;
                    // The stream reports the call's own PROFILE record
                    // once its consumer drains or stops it, never a zero
                    // probe at this tail.
                    defer_produced(out, metrics_tick)
                } else if call_product_parks(clauses.get(i + 1), clause) {
                    park_and_defer(
                        call_subquery_feed_over(ctx, qctx, stream, spec, record),
                        metrics_tick,
                    )
                } else {
                    RowStream::held(exec_call_subquery(ctx, qctx, stream.drain()?, spec)?)
                }
            }
            Clause::Conditional {
                branches,
                else_query,
            } => {
                let cond_branches = ConditionalBranches::new(branches, else_query.as_deref());
                let part_scope = current_scope(&self.working, self.base_scope);
                let carry_scope = i + 1 < clauses.len();
                let single_branch = branches.len() == 1 && else_query.is_none();
                let streams = !crate::exec::evidence::clause_evidence(clause).writes
                    && (single_branch
                        || conditional_follower_order_insensitive(clauses.get(i + 1)));
                if !streams {
                    let input = stream.drain()?;
                    let mut out = Vec::new();
                    eval_conditional_grouped_into(
                        graph,
                        input,
                        &cond_branches,
                        params,
                        qctx,
                        part_scope,
                        &mut out,
                    )?;
                    if carry_scope {
                        part_scope.carry_into(&mut out);
                    }
                    RowStream::held(out)
                } else {
                    let outer_scope = part_scope.to_owned_scope();
                    let mapped = stream.map_batches(
                        move |batch| {
                            let mut out = Vec::new();
                            eval_conditional_into(
                                graph,
                                batch,
                                &cond_branches,
                                params,
                                qctx,
                                Scope::from(outer_scope.as_ref()),
                                &mut out,
                            )?;
                            if carry_scope {
                                Scope::from(outer_scope.as_ref()).carry_into(&mut out);
                            }
                            Ok(out)
                        },
                        record,
                    );
                    defer_produced(mapped, metrics_tick)
                }
            }
            Clause::Foreach {
                variable,
                list,
                clauses,
            } => {
                let foreach_scope = current_scope(&self.working, self.base_scope).to_owned_scope();
                write_and_defer(
                    stream,
                    record,
                    move |rows| {
                        exec_foreach(
                            ctx,
                            &rows,
                            variable,
                            list,
                            clauses,
                            qctx,
                            Scope::from(foreach_scope.as_ref()),
                        )?;
                        Ok(rows)
                    },
                    metrics_tick,
                )?
            }
            Clause::Use { .. } => stream,
            Clause::Match { .. } => {
                let mut arm = exec_match_arm(
                    ctx,
                    stream.drain()?,
                    clauses,
                    i,
                    self.slots,
                    current_scope(&self.working, self.base_scope),
                    self.profile,
                )?;
                self.last_result = arm.last_result.or(self.last_result.take());
                frame.skip = arm.skip;
                frame.ladder = arm.ladder;
                if let Some(fold) = arm.folded.take() {
                    // A folded MATCH is always consumed by the very next
                    // clause (a `WITH`/`RETURN`, the only shapes a fold
                    // lands), so the slot is empty here: a fold meeting an
                    // occupied slot is an engine wiring error, never a
                    // silent precedence.
                    if self.folded.is_some() {
                        return Err(Error::internal(
                            "a folded MATCH met a feed that was never consumed",
                        ));
                    }
                    self.folded = Some(fold);
                }
                self.rows_source = arm.rows_source;
                if let Some(tick) = metrics_tick.as_mut() {
                    tick.streamed = arm.streamed;
                }
                RowStream::held(arm.rows)
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
            } => write_and_defer(
                stream,
                record,
                |rows| exec_merge(graph, rows, pattern, on_create, on_match, params),
                metrics_tick,
            )?,
            Clause::Delete {
                detach,
                expressions,
            } => {
                // DELETE's rels-before-nodes is a whole-clause invariant: a
                // row's relationship delete may be the one detaching a node
                // a later row deletes (`DELETE r0, n`), so the arm holds its
                // driving input and resolves every row's targets before the
                // first node delete — one delete_values pass, never a
                // per-batch split (ADR-0676; the spec corpus's Set pin). The
                // held stream records through the shared clause-exit tail,
                // the `Match` arm's shape.
                RowStream::held(exec_delete(
                    graph,
                    stream.drain()?,
                    *detach,
                    expressions,
                    params,
                )?)
            }
            Clause::Set { items } => write_and_defer(
                stream,
                record,
                |rows| exec_set(graph, rows, items, params),
                metrics_tick,
            )?,
            Clause::Remove { items } => write_and_defer(
                stream,
                record,
                |rows| exec_remove(graph, rows, items, params),
                metrics_tick,
            )?,
            Clause::Unwind { expression, alias } => {
                let feed = unwind_feed(ctx, &clauses[i + 1..], stream, expression, alias, record);
                if projection_follows(clauses.get(i + 1)) {
                    park_and_defer(feed, metrics_tick)
                } else {
                    // The expanding form: a follower that is not a projection
                    // pulls the generator's rows as it consumes them
                    // (ADR-0660's `expand` disposition) instead of holding the
                    // expansion. The stream carries the generator's facts, so
                    // the clause reports the rows it produced when the
                    // follower drains it — the tail must not record its zero
                    // probe in the meantime.
                    defer_produced(RowStream::expanding(feed), metrics_tick)
                }
            }
            Clause::Call {
                name,
                args,
                yield_items,
                optional,
                where_clause,
            } => {
                // The CALL arm's body — the call's one resolution, the
                // parking, the materializing run and the pad's completion —
                // lives in the `procedures` directory module
                // (`procedures::exec_call_clause`, beside `resolve_call`
                // and the classification it reads; stellar round 2,
                // F-2-2). A projection follower — the same
                // `projection_follows` guard `UNWIND` and `LOAD CSV` park
                // by — keeps the call's generator instead of its rows: the
                // composed input-rows × procedure-rows product is never
                // held (ADR-0555).
                let part_scope = current_scope(&self.working, self.base_scope);
                match exec_call_clause(
                    ctx,
                    stream,
                    CallSpec {
                        name,
                        source: args,
                        yield_items,
                        optional: *optional,
                        where_clause: where_clause.as_ref(),
                    },
                    CallPipeline {
                        record,
                        parks: projection_follows(clauses.get(i + 1)),
                        terminal: i + 1 == clauses.len(),
                    },
                    || scope_names_before_call(graph, &clauses[..i], part_scope),
                )? {
                    CallClauseOut::Ran {
                        rows: call_rows,
                        result: call_result,
                    } => {
                        self.last_result = call_result.or(self.last_result.take());
                        RowStream::held(call_rows)
                    }
                    CallClauseOut::Parked(feed) => park_and_defer(feed, metrics_tick),
                }
            }
            Clause::With { .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                if streams_mapping_with(rows_from, self.folded.is_some(), &stream, &spec) {
                    defer_produced(
                        stream_with(
                            ctx,
                            stream,
                            &spec,
                            current_scope(&self.working, self.base_scope),
                            record,
                        )?,
                        metrics_tick,
                    )
                } else {
                    let mut rows = project_clause(
                        ctx,
                        stream,
                        &mut self.folded,
                        &spec,
                        false,
                        rows_from,
                        current_scope(&self.working, self.base_scope),
                        metrics_tick,
                    )?;
                    current_scope(&self.working, self.base_scope).carry_into(&mut rows);
                    RowStream::held(rows)
                }
            }
            Clause::Return { items, .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                let streamed_to = match &mut self.terminal {
                    Terminal::Stream(sink)
                        if self.folded.is_none()
                            && !matches!(rows_from, RowSource::SinkLanded(_)) =>
                    {
                        Some(&mut **sink)
                    }
                    _ => None,
                };
                if let Some(sink) = streamed_to {
                    self.last_result = Some(stream_terminal_return(
                        ctx,
                        stream,
                        sink,
                        &TerminalProjection {
                            class: classed(
                                graph,
                                &spec,
                                current_scope(&self.working, self.base_scope),
                            )?,
                            scope: current_scope(&self.working, self.base_scope),
                            clauses,
                        },
                        rows_from,
                    )?);
                    RowStream::held(Vec::new())
                } else {
                    let mut rows = project_clause(
                        ctx,
                        stream,
                        &mut self.folded,
                        &spec,
                        true,
                        rows_from,
                        current_scope(&self.working, self.base_scope),
                        metrics_tick,
                    )?;
                    if let Some(tick) = metrics_tick.take() {
                        tick.record(i, &rows, frame.ladder);
                    }
                    self.last_result = Some(return_result(
                        graph,
                        items,
                        clauses,
                        &mut rows,
                        current_scope(&self.working, self.base_scope),
                    )?);
                    RowStream::held(rows)
                }
            }
        })
    }
}

/// Run one `WITH`/`RETURN` projection over the clause loop's one input —
/// the stream slot, or the `MATCH`-folded aggregation — and close a fused
/// generator it drained. The projection's other input, the `MATCH`-folded
/// aggregation, is the one value that is not a row stream; it is never
/// present beside a non-empty stream.
#[allow(clippy::too_many_arguments)]
fn project_clause<'a>(
    ctx: ExecCtx<'a>,
    stream: RowStream<'a>,
    folded: &mut Option<Aggregation<'a>>,
    spec: &ProjectionFields<'a>,
    inflate: bool,
    rows_from: RowSource,
    scope: Scope<'_>,
    tick: &mut Option<ProfileTick<'a>>,
) -> Result<Vec<Row>> {
    let facts = stream.facts();
    let input = match folded.take() {
        Some(aggregation) => {
            if !stream.is_empty_held() {
                return Err(Error::internal("a folded MATCH met a non-empty feed"));
            }
            ProjectionInput::Feed(RowFeed::Folded(Box::new(aggregation)))
        }
        None => match rows_from {
            RowSource::SinkProjected => ProjectionInput::SinkProjected(stream.into_held()?),
            RowSource::SinkLanded(tail) => {
                ProjectionInput::SinkLanded(tail.into_landed(stream.into_held()?))
            }
            RowSource::Bindings => ProjectionInput::Feed(RowFeed::Held(stream)),
        },
    };
    let rows = project_rows(ctx, input, spec, inflate, scope)?;
    finish_parked_feed(facts, tick.as_mut());
    Ok(rows)
}

/// Whether the clause immediately following a multi-branch read-only
/// `Clause::Conditional` is insensitive to incoming row order, so streaming in
/// input-row order produces the same answer as branch-grouped order (ADR-0883):
/// a projection without `WHERE` or order-sensitive aggregates (`collect`) that
/// either sorts its output (`ORDER BY`) or performs an ungrouped aggregation
/// (emitting at most one row, so group landing order is not observable).
fn conditional_follower_order_insensitive(next: Option<&Clause>) -> bool {
    let Some(fields) = next.and_then(ProjectionFields::from_clause) else {
        return false;
    };
    if fields.where_clause.is_some() {
        return false;
    }
    if fields
        .items
        .iter()
        .any(|item| expr_has_order_sensitive_aggregate(&item.expr))
    {
        return false;
    }
    let ungrouped_aggregate = fields.group_by.is_none_or(<[relate_ir::Expr]>::is_empty)
        && !fields.items.is_empty()
        && fields
            .items
            .iter()
            .all(|item| crate::eval::is_agg_expr(&item.expr));
    !fields.order.is_empty() || ungrouped_aggregate
}

fn expr_has_order_sensitive_aggregate(expr: &relate_ir::Expr) -> bool {
    expr.any(&mut |node| {
        matches!(
            node,
            relate_ir::Expr::Function { name, .. }
                if name.with_str(relate_ir::classify_aggregate)
                    == Some(relate_ir::AggregateKind::Collect)
        )
    })
}
