//! Composable Worst-Case Optimal Join (WCOJ) multi-way sorted CSR `Intersect`
//! operator for cyclic fixed-length patterns (ADR-0749).
//!
//! When closing a vertex with `k >= 2` already-bound neighbors, lazily loads
//! and caches `(peer, rid)` sorted adjacency slices via [`CsrCache`], orders
//! the `k` lists by degree ascending, and streams galloping intersection from
//! the smallest list at every level. Handles parallel edges, self-loops,
//! `DifferentRelationships` vs `RepeatableElements`, `NodeBytecode` filters,
//! write overlays, counting mode (`count(*)` / `count(v)` without row
//! allocation), and push-streaming row emission (`MatchTail`, `MatchCap`,
//! `RowFold`).

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::{NodeId, RelId, Result};
use relate_ir::{
    classify_aggregate, expr_vars, pattern_prop_key, AggregateKind, Clause, Direction, Expr,
    MatchMode, PathPattern, Projection,
};
use relate_names::{NamedToken, SmallName};
use relate_planner::{plan_wcoj, MatchStrategy, WcojPlan};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::exec::agg_fold::FoldedReturn;
use crate::exec::graph_stats::GraphStats;
use crate::exec::kernels::count_fold_tail;
use crate::exec::kernels::program::InternedLabels;
use crate::exec::match_clause::MatchClauseInputs;
use crate::exec::pattern_policies::{MatchReduce, MatchTail};
use crate::exec::profiling::count_neighbor_walks;
use crate::exec::pushdown::{flatten_and_owned, match_scope, residual_ok, MatchCap, Residual};
use crate::graph::PeerHop;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{bind_node_stub, bind_rel_stub, node_candidates};
use crate::row::Row;
use crate::store::RelTypes;

use super::csr_intersect::{
    count_valid_rel_tuples, intersect_k_slices, peer_run, CsrCache, LoadedSlice,
};

#[cfg(test)]
thread_local! {
    pub(crate) static WCOJ_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static WCOJ_ENGAGED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Test helper: run `f` with WCOJ intersect disabled, restoring the flag afterwards.
#[cfg(test)]
pub(crate) fn with_wcoj_disabled<R>(f: impl FnOnce() -> R) -> R {
    crate::exec::test_support::with_flag_disabled(&WCOJ_DISABLED, f)
}

/// Test helper: drain the WCOJ engagement counter.
#[cfg(test)]
pub(crate) fn take_wcoj_engagements() -> u32 {
    WCOJ_ENGAGED.with(|c| c.replace(0))
}

pub(crate) fn wcoj_disabled() -> bool {
    #[cfg(test)]
    {
        WCOJ_DISABLED.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Prepared per-vertex static label checks and compiled `NodeBytecode`.
struct VertexFilter<'a> {
    labels: Vec<InternedLabels<'a>>,
    bytecode: Option<PreparedBytecode<'static>>,
}

impl VertexFilter<'_> {
    fn admits(&mut self, ctx: ExecCtx<'_>, node: NodeId) -> Result<bool> {
        for lbl in &self.labels {
            if !lbl.admits(ctx.graph, node) {
                return Ok(false);
            }
        }
        if let Some(bc) = &mut self.bytecode {
            return bc.admits(ctx, node);
        }
        Ok(true)
    }
}

struct ResolvedBackEdge {
    from_level: usize,
    dir: Direction,
    type_slot: u16,
    edge_slot: usize,
}

struct ResolvedSelfLoop {
    dir: Direction,
    type_slot: u16,
    edge_slot: usize,
}

struct LevelSpec<'a> {
    variable: Option<SmallName>,
    filter: VertexFilter<'a>,
    back_edges: Vec<ResolvedBackEdge>,
    self_loops: Vec<ResolvedSelfLoop>,
}

/// Deduplicated relationship type filters shared across pattern edges.
struct TypeTable {
    keys: Vec<Vec<SmallName>>,
    resolved: Vec<RelTypes>,
}

impl TypeTable {
    fn new() -> Self {
        Self {
            keys: Vec::new(),
            resolved: Vec::new(),
        }
    }

    fn intern(&mut self, graph: &ExecGraph<'_>, rel: &relate_ir::RelPattern) -> u16 {
        let mut names: Vec<SmallName> = rel.type_names().cloned().collect();
        names.sort_unstable();
        names.dedup();
        if let Some(pos) = self.keys.iter().position(|k| k == &names) {
            return pos as u16;
        }
        let slot = self.resolved.len() as u16;
        self.resolved.push(graph.rel_types_of(rel));
        self.keys.push(names);
        slot
    }
}

/// Compiled WCOJ program ready for either counting or row-emitting execution.
struct CompiledWcoj<'a> {
    levels: Vec<LevelSpec<'a>>,
    types: TypeTable,
    edge_vars: Vec<Option<SmallName>>,
    start_occ: (usize, usize),
    all_conjuncts: Vec<Expr>,
    residual_conjuncts: Vec<Expr>,
    match_mode: MatchMode,
}

impl<'a> CompiledWcoj<'a> {
    fn compile(
        ctx: ExecCtx<'_>,
        patterns: &'a [PathPattern],
        where_clause: Option<&Expr>,
        match_mode: MatchMode,
        plan: &WcojPlan,
    ) -> Result<Option<Self>> {
        let all_conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();

        // Partition clause WHERE conjuncts into single-vertex vs multi-variable residual.
        let mut single_var_conjuncts: Vec<Vec<&Expr>> = vec![Vec::new(); plan.vertices.len()];
        let mut residual_conjuncts: Vec<Expr> = Vec::new();
        let mut vars_buf: HashSet<String> = HashSet::new();

        for c in &all_conjuncts {
            vars_buf.clear();
            expr_vars(c, &mut vars_buf);
            if vars_buf.len() == 1 {
                let only = vars_buf.iter().next().expect("len == 1");
                if let Some(lvl) = plan
                    .vertices
                    .iter()
                    .position(|v| v.variable.as_ref().is_some_and(|n| n == only.as_str()))
                {
                    single_var_conjuncts[lvl].push(c);
                    continue;
                }
            }
            residual_conjuncts.push(c.clone());
        }

        let mut types = TypeTable::new();
        let mut edge_vars: Vec<Option<SmallName>> = Vec::with_capacity(plan.edge_count);
        let mut levels: Vec<LevelSpec<'a>> = Vec::with_capacity(plan.vertices.len());

        for (lvl, vp) in plan.vertices.iter().enumerate() {
            let mut labels: Vec<InternedLabels<'a>> = Vec::new();
            let mut prop_entries: Vec<(NamedToken, &Expr)> = Vec::new();
            let mut inline_where: Vec<&Expr> = Vec::new();

            for &(pi, ni) in &vp.occurrences {
                let np = &patterns[pi].nodes[ni];
                if !np.labels.is_empty() {
                    labels.push(InternedLabels::resolve(ctx, np));
                }
                if let Some(props_expr) = &np.properties {
                    match props_expr {
                        Expr::Map(entries) => {
                            for (k, v) in entries {
                                prop_entries.push((pattern_prop_key(&np.prop_keys, k), v));
                            }
                        }
                        _ => return Ok(None),
                    }
                }
                if let Some(w) = &np.where_clause {
                    inline_where.push(w);
                }
            }

            // Compile property entries + single-vertex WHERE predicates via NodeBytecode.
            let mut compiled_exprs: Vec<&Expr> = Vec::new();
            for &expr in inline_where.iter().chain(single_var_conjuncts[lvl].iter()) {
                if NodeBytecode::compile_entries_and_exprs(
                    vp.variable.as_ref(),
                    std::iter::empty(),
                    std::iter::once(expr),
                )
                .is_some()
                {
                    compiled_exprs.push(expr);
                } else {
                    residual_conjuncts.push(expr.clone());
                }
            }

            let bytecode = if !prop_entries.is_empty() || !compiled_exprs.is_empty() {
                let Some(code) = NodeBytecode::compile_entries_and_exprs(
                    vp.variable.as_ref(),
                    prop_entries.iter().cloned(),
                    compiled_exprs.iter().copied(),
                ) else {
                    return Ok(None);
                };
                Some(code.prepare_owned(ctx)?)
            } else {
                None
            };

            let mut back_edges = Vec::with_capacity(vp.backward_edges.len());
            for be in &vp.backward_edges {
                let rp = &patterns[be.edge.pat_idx].rels[be.edge.rel_idx];
                let type_slot = types.intern(ctx.graph, rp);
                let edge_slot = edge_vars.len();
                edge_vars.push(be.edge.variable.clone());
                back_edges.push(ResolvedBackEdge {
                    from_level: be.from_level,
                    dir: be.dir_from_bound,
                    type_slot,
                    edge_slot,
                });
            }

            let mut self_loops = Vec::with_capacity(vp.self_loops.len());
            for sl in &vp.self_loops {
                let rp = &patterns[sl.pat_idx].rels[sl.rel_idx];
                let type_slot = types.intern(ctx.graph, rp);
                let edge_slot = edge_vars.len();
                edge_vars.push(sl.variable.clone());
                self_loops.push(ResolvedSelfLoop {
                    dir: rp.direction,
                    type_slot,
                    edge_slot,
                });
            }

            levels.push(LevelSpec {
                variable: vp.variable.clone(),
                filter: VertexFilter { labels, bytecode },
                back_edges,
                self_loops,
            });
        }

        let start_occ = *plan.vertices[0]
            .occurrences
            .iter()
            .max_by_key(|&&(pi, ni)| {
                let np = &patterns[pi].nodes[ni];
                (np.properties.is_some() as usize, np.labels.len())
            })
            .expect("vertex has at least one occurrence");

        Ok(Some(Self {
            levels,
            types,
            edge_vars,
            start_occ,
            all_conjuncts,
            residual_conjuncts,
            match_mode,
        }))
    }
}

enum WcojSink<'a, 'c, 'cap> {
    Count {
        total: &'c mut u128,
    },
    Rows {
        entering: &'a Row,
        tail: MatchTail<'a>,
        cap: Option<&'c mut MatchCap<'cap>>,
        on_row: &'c mut dyn FnMut(Row) -> Result<ControlFlow<()>>,
    },
}

struct WcojState<'a, 'c, 'cap> {
    ctx: ExecCtx<'a>,
    program: CompiledWcoj<'a>,
    cache: CsrCache,
    bound_nodes: Vec<NodeId>,
    bound_rels: Vec<RelId>,
    used_rels: Vec<RelId>,
    residual_scope: HashSet<String>,
    sink: WcojSink<'a, 'c, 'cap>,
}

impl WcojState<'_, '_, '_> {
    fn run(&mut self, patterns: &[PathPattern]) -> Result<()> {
        let (pi, ni) = self.program.start_occ;
        let empty = Row::new();
        let candidates = node_candidates(
            self.ctx.graph,
            &patterns[pi].nodes[ni],
            &empty,
            self.ctx.params,
            &self.program.all_conjuncts,
        )?;

        for cand in candidates {
            self.ctx.graph.cancel_tick()?;
            if !self.program.levels[0].filter.admits(self.ctx, cand)? {
                continue;
            }
            self.bound_nodes[0] = cand;
            if self.enter_with_self_loops(0, cand, &[])?.is_break() {
                break;
            }
        }
        Ok(())
    }

    fn enter_with_self_loops(
        &mut self,
        level: usize,
        cand: NodeId,
        back_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        let n_self = self.program.levels[level].self_loops.len();
        if n_self == 0 {
            return self.assign_edges_and_descend(level, back_runs, &[]);
        }

        let mut loaded: Vec<LoadedSlice> = Vec::with_capacity(n_self);
        for si in 0..n_self {
            let sl = &self.program.levels[level].self_loops[si];
            let types = &self.program.types.resolved[sl.type_slot as usize];
            let slice = self
                .cache
                .load(self.ctx.graph, cand, sl.dir, sl.type_slot, types)?;
            if peer_run(slice.as_slice(), cand).is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            loaded.push(slice);
        }

        let sl_slices: Vec<&[PeerHop]> = loaded
            .iter()
            .map(|s| peer_run(s.as_slice(), cand))
            .collect();
        self.assign_edges_and_descend(level, back_runs, &sl_slices)
    }

    fn assign_edges_and_descend(
        &mut self,
        level: usize,
        back_runs: &[&[PeerHop]],
        self_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        let last_level = self.program.levels.len() - 1;
        if level == last_level
            && self.program.residual_conjuncts.is_empty()
            && matches!(self.sink, WcojSink::Count { .. })
        {
            let mut all_runs: Vec<&[PeerHop]> =
                Vec::with_capacity(back_runs.len() + self_runs.len());
            all_runs.extend_from_slice(back_runs);
            all_runs.extend_from_slice(self_runs);
            let mult = count_valid_rel_tuples(&all_runs, &self.used_rels, self.program.match_mode);
            if let WcojSink::Count { total } = &mut self.sink {
                **total = total.saturating_add(mult);
            }
            return Ok(ControlFlow::Continue(()));
        }

        let mut edge_slots: Vec<usize> = Vec::with_capacity(back_runs.len() + self_runs.len());
        for be in &self.program.levels[level].back_edges {
            edge_slots.push(be.edge_slot);
        }
        for sl in &self.program.levels[level].self_loops {
            edge_slots.push(sl.edge_slot);
        }

        let mut all_runs: Vec<&[PeerHop]> = Vec::with_capacity(edge_slots.len());
        all_runs.extend_from_slice(back_runs);
        all_runs.extend_from_slice(self_runs);

        self.assign_edge_rec(level, 0, &edge_slots, &all_runs)
    }

    fn assign_edge_rec(
        &mut self,
        level: usize,
        idx: usize,
        edge_slots: &[usize],
        all_runs: &[&[PeerHop]],
    ) -> Result<ControlFlow<()>> {
        if idx == all_runs.len() {
            let last_level = self.program.levels.len() - 1;
            return if level == last_level {
                self.emit_leaf()
            } else {
                self.descend_level(level + 1)
            };
        }

        let slot = edge_slots[idx];
        let enforce_unique = self.program.match_mode == MatchMode::DifferentRelationships;
        for hop in all_runs[idx] {
            if enforce_unique && self.used_rels.contains(&hop.rid) {
                continue;
            }
            self.bound_rels[slot] = hop.rid;
            self.used_rels.push(hop.rid);
            let flow = self.assign_edge_rec(level, idx + 1, edge_slots, all_runs)?;
            self.used_rels.pop();
            if flow.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn descend_level(&mut self, level: usize) -> Result<ControlFlow<()>> {
        let k = self.program.levels[level].back_edges.len();
        debug_assert!(k >= 1);

        // Order backward edges by approximate degree ascending before loading so an
        // empty neighbor short-circuits without loading high-degree hubs.
        let mut load_order: Vec<(usize, usize)> = (0..k)
            .map(|bi| {
                let be = &self.program.levels[level].back_edges[bi];
                let from_node = self.bound_nodes[be.from_level];
                let types = &self.program.types.resolved[be.type_slot as usize];
                let approx = self
                    .ctx
                    .graph
                    .typed_adj_len_resolved(from_node, be.dir, types);
                (approx, bi)
            })
            .collect();
        if k > 1 {
            load_order.sort_unstable_by_key(|&(deg, _)| deg);
        }

        let mut loaded: Vec<Option<LoadedSlice>> = (0..k).map(|_| None).collect();
        for &(_, bi) in &load_order {
            let be = &self.program.levels[level].back_edges[bi];
            let from_node = self.bound_nodes[be.from_level];
            let types = &self.program.types.resolved[be.type_slot as usize];
            let slice = self
                .cache
                .load(self.ctx.graph, from_node, be.dir, be.type_slot, types)?;
            if slice.is_empty() {
                return Ok(ControlFlow::Continue(()));
            }
            loaded[bi] = Some(slice);
        }

        if k == 1 {
            let slice = loaded[0].as_ref().expect("loaded").as_slice();
            let mut i = 0usize;
            while i < slice.len() {
                self.ctx.graph.cancel_tick()?;
                let cand = slice[i].peer;
                let mut end = i + 1;
                while end < slice.len() && slice[end].peer == cand {
                    end += 1;
                }
                let run = &slice[i..end];
                i = end;

                if !self.program.levels[level].filter.admits(self.ctx, cand)? {
                    continue;
                }
                self.bound_nodes[level] = cand;
                if self.enter_with_self_loops(level, cand, &[run])?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            return Ok(ControlFlow::Continue(()));
        }

        // k >= 2: multi-way sorted CSR galloping intersection streamed directly
        // at every level (leaf and non-leaf) via detached `LoadedSlice` handles.
        let slices: Vec<&[PeerHop]> = loaded
            .iter()
            .map(|s| s.as_ref().expect("loaded").as_slice())
            .collect();

        intersect_k_slices(&slices, |cand, runs| {
            self.ctx.graph.cancel_tick()?;
            if !self.program.levels[level].filter.admits(self.ctx, cand)? {
                return Ok(ControlFlow::Continue(()));
            }
            self.bound_nodes[level] = cand;
            self.enter_with_self_loops(level, cand, runs)
        })
    }

    fn build_bound_row(&self, base: Option<&Row>) -> Row {
        let mut row = base.cloned().unwrap_or_default();
        for (lvl, spec) in self.program.levels.iter().enumerate() {
            if let Some(var) = &spec.variable {
                row.insert(
                    var.to_string(),
                    bind_node_stub(self.ctx.graph, self.bound_nodes[lvl]),
                );
            }
        }
        for (slot, var) in self.program.edge_vars.iter().enumerate() {
            if let Some(var) = var {
                row.insert(
                    var.to_string(),
                    bind_rel_stub(self.ctx.graph, self.bound_rels[slot]),
                );
            }
        }
        row
    }

    fn emit_leaf(&mut self) -> Result<ControlFlow<()>> {
        let has_residual = !self.program.residual_conjuncts.is_empty();
        let row_opt = match &self.sink {
            WcojSink::Count { .. } => has_residual.then(|| self.build_bound_row(None)),
            WcojSink::Rows { entering, .. } => Some(self.build_bound_row(Some(entering))),
        };
        if has_residual {
            let row = row_opt.as_ref().expect("built when residual present");
            let residual = Residual {
                conjuncts: &self.program.residual_conjuncts,
                scope: &self.residual_scope,
            };
            if !residual_ok(self.ctx.graph, row, self.ctx.params, &residual)? {
                return Ok(ControlFlow::Continue(()));
            }
        }
        match &mut self.sink {
            WcojSink::Count { total } => {
                **total = total.saturating_add(1);
                Ok(ControlFlow::Continue(()))
            }
            WcojSink::Rows {
                tail, cap, on_row, ..
            } => {
                let row = row_opt.expect("built for rows sink");
                if let Some(finished) = tail.finish_row(self.ctx.graph, row, cap.as_deref_mut())? {
                    if on_row(finished)?.is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                    if cap.as_ref().is_some_and(|c| c.full()) {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            }
        }
    }
}

fn wcoj_counted_return<'c>(
    clause: Option<&'c Clause>,
    patterns: &[PathPattern],
) -> Option<&'c Projection> {
    let Some(Clause::Return {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
    }) = clause
    else {
        return None;
    };
    let ([item], true) = (items.as_slice(), order.is_empty()) else {
        return None;
    };
    match &item.expr {
        Expr::CountStar => Some(item),
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(classify_aggregate) == Some(AggregateKind::Count) => {
            let [Expr::Variable(var)] = args.as_slice() else {
                return None;
            };
            let is_pattern_var = patterns.iter().any(|p| {
                p.nodes.iter().any(|n| n.variable.as_ref() == Some(var))
                    || p.rels.iter().any(|r| r.variable.as_ref() == Some(var))
            });
            is_pattern_var.then_some(item)
        }
        _ => None,
    }
}

/// Counting-mode WCOJ entry point for `MATCH <cyclic> RETURN count(*)` / `count(v)`.
pub(crate) fn try_fold_wcoj_count(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clauses: &[Clause],
) -> Result<Option<FoldedReturn>> {
    if wcoj_disabled() {
        return Ok(None);
    }
    let [entering] = rows else {
        return Ok(None);
    };
    let Some(Clause::Match {
        optional: false,
        match_mode,
        patterns,
        where_clause,
        search: None,
        ..
    }) = clauses.first()
    else {
        return Ok(None);
    };
    let Some(item) = wcoj_counted_return(clauses.get(1), patterns) else {
        return Ok(None);
    };
    if entering.iter().next().is_some() {
        return Ok(None);
    }

    let empty_bound = HashSet::new();
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let Some(plan) = plan_wcoj(patterns, where_clause.as_ref(), &empty_bound, &stats) else {
        return Ok(None);
    };
    let Some(program) =
        CompiledWcoj::compile(ctx, patterns, where_clause.as_ref(), *match_mode, &plan)?
    else {
        return Ok(None);
    };

    #[cfg(test)]
    WCOJ_ENGAGED.with(|c| c.set(c.get() + 1));

    let n_verts = program.levels.len();
    let n_edges = program.edge_vars.len();
    let residual_scope = match_scope(ctx.graph, entering, patterns);
    let cache = CsrCache::new(ctx.graph)?;
    let mut total = 0u128;
    let store_reads = {
        let mut state = WcojState {
            ctx,
            program,
            cache,
            bound_nodes: vec![0; n_verts],
            bound_rels: vec![0; n_edges],
            used_rels: Vec::with_capacity(n_edges),
            residual_scope,
            sink: WcojSink::Count { total: &mut total },
        };
        state.run(patterns)?;
        state.cache.store_reads
    };
    count_neighbor_walks(store_reads);

    Ok(count_fold_tail(ctx.graph, total, item))
}

/// Push-streaming WCOJ entry point inside `run_match_operator_ladder`.
///
/// Streams every matched and reduced row directly into `on_row` (never
/// accumulating an intermediate `Vec<Row>`), returning `Ok(true)` when WCOJ
/// handled the clause or `Ok(false)` when declined.
pub(crate) fn try_wcoj_intersect(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    cap: Option<&mut MatchCap<'_>>,
    reduce: Option<&MatchReduce<'_>>,
    planned_strategy: Option<MatchStrategy>,
    mut on_row: impl FnMut(Row) -> Result<ControlFlow<()>>,
) -> Result<bool> {
    if wcoj_disabled() || clause.optional {
        return Ok(false);
    }
    if planned_strategy != Some(MatchStrategy::WcojIntersect) {
        return Ok(false);
    }
    let [entering] = rows else {
        return Ok(false);
    };

    let bound: HashSet<String> = entering.iter().map(|(k, _)| k.to_string()).collect();
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let Some(plan) = plan_wcoj(clause.patterns, clause.where_clause, &bound, &stats) else {
        return Ok(false);
    };
    let Some(program) = CompiledWcoj::compile(
        ctx,
        clause.patterns,
        clause.where_clause,
        clause.match_mode,
        &plan,
    )?
    else {
        return Ok(false);
    };

    #[cfg(test)]
    WCOJ_ENGAGED.with(|c| c.set(c.get() + 1));

    let n_verts = program.levels.len();
    let n_edges = program.edge_vars.len();
    let residual_scope = match_scope(ctx.graph, entering, clause.patterns);
    let cache = CsrCache::new(ctx.graph)?;
    let mut state = WcojState {
        ctx,
        program,
        cache,
        bound_nodes: vec![0; n_verts],
        bound_rels: vec![0; n_edges],
        used_rels: Vec::with_capacity(n_edges),
        residual_scope,
        sink: WcojSink::Rows {
            entering,
            tail: MatchTail::Finish { reduce },
            cap,
            on_row: &mut on_row,
        },
    };
    state.run(clause.patterns)?;
    count_neighbor_walks(state.cache.store_reads);

    Ok(true)
}
