//! One routed pattern against one input row: the row's endpoint anchoring,
//! resolved once, picks the searches; each (start, end) partition binds
//! its selected trails the way the GPM walker does.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use relate_core::{Error, NodeId, RelId, Result, Value};
use relate_ir::{Expr, NodePattern, PathPattern, RelPattern};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{NodeBytecode, PreparedBytecode};
use crate::eval::{expr_vars, predicate_holds};
use crate::exec::candidates::node_ok;
use crate::exec::gpm::{gpm_bind_node, unbounded_dfs_cap};
use crate::exec::kernels::program::InternedLabels;
use crate::exec::pushdown::conjuncts_hold;
use crate::pattern_walk::{
    bind_node_stub, bind_path_names, bind_rel_stub, bind_rel_stub_list, memoized_path_rung,
};
use crate::row::{Row, RowRung};
use crate::shortest::{path_from_trail, EdgeAdmission, Search};
use crate::ExecGraph;

use super::super::sink::MatchedSink;
use super::anchor::Anchor;
use super::filters::{PathFilter, RouteFilters};
use super::guard::{InnerNode, InnerPlan, Keep, QppInner, Shape};
use super::k_select;
use super::memoised_verdicts;
#[cfg(test)]
use super::note_qpp_plan;
use super::rel_admission;
use super::trail_walk;
use super::RouteCaches;

/// The (s, e) pair trail reader a partition's source holds — the fn
/// pointer spelling names it for the one sourceless call site
/// ([`Route::no_pair_source`]); every real source is a closure.
type PairSource = fn(NodeId, NodeId) -> Result<Vec<Vec<RelId>>>;

/// How a (start, end) partition selects its trails, decided once per route
/// in [`Route::try_new`].
#[derive(Clone, Copy)]
enum PartitionArm {
    /// An inline predicate filters the search: walk trails in ascending
    /// length and answer the first satisfying length.
    Filtered,
    /// A count selector: the length-class walk picks its `k`.
    Counted(Keep),
    /// The search's own trails.
    Plain,
}

/// One routed pattern evaluated against one input row.
pub(super) struct Route<'a> {
    pub(super) ctx: ExecCtx<'a>,
    path: &'a PathPattern,
    pub(super) row: &'a Row,
    pub(super) shape: Shape<'a>,
    pub(super) search: Search<'a, 'a>,
    /// The `WHERE` conjuncts, split by what they read. `path` is `Some`
    /// when a predicate filters the *search*: the route then walks trails
    /// in ascending length and answers the first length at which a trail
    /// satisfies it, instead of the one shortest trail. `pair` drops a
    /// same-node pair before 51N23 can reject it.
    pub(super) filters: RouteFilters<'a>,
    /// The partition's selection arm, from the selector and the filters.
    arm: PartitionArm,
    /// The unbounded DFS cap memo — the route-granularity spelling of the
    /// walk memo `GpmCtx::unbounded_dfs_cap` takes: filled on the first
    /// unbounded filtered partition, read by every later one, so the rel
    /// table is enumerated once per route instead of once per partition.
    /// A bounded pattern never fills it.
    unbounded_cap: OnceCell<u32>,
    /// The trail rows' path-name rung memo — built from the first bound
    /// trail's row (every trail binds the same names against the one
    /// input row), one per route, stamped by every later trail.
    path_rung: Cell<Option<RowRung>>,
    /// The rows this route offered, whatever the sink did with them: the
    /// fan drivers' "did this layer produce a row" fact, read as a
    /// before/after around a layer.
    emitted: Cell<usize>,
    /// The consumer's halt cell — a probe's verdict, or the collecting
    /// sink's cap-full cell: raised once it needs no more rows, read only
    /// through [`Self::halted`]. Every sink has one, so it is not optional.
    halt: &'a Cell<bool>,
    /// The pattern-tier route caches (see [`RouteCaches`]): the last
    /// start's reach set and the filtered endpoint sides, one carrier the
    /// route reads both through.
    pub(super) caches: &'a RouteCaches,
    /// Prepared boundary node filters for 1-hop QPPs, shared between the BFS
    /// interior predicate and endpoint admission checks.
    qpp_filters: Option<Rc<QppFilters<'a>>>,
}

impl<'a> Route<'a> {
    /// The fallible constructor: `None` is the route declining the pattern
    /// — the decision happens here, before the sink exists in the caller's
    /// hands, so a declined pattern can never have had a row pushed into
    /// it. A pattern whose predicate the search cannot decide against the
    /// rows it binds enumerates instead.
    pub(super) fn try_new(
        ctx: ExecCtx<'a>,
        path: &'a PathPattern,
        row: &'a Row,
        shape: Shape<'a>,
        sink: &MatchedSink<'a, '_>,
        caches: &'a RouteCaches,
    ) -> Option<Self> {
        // The route's halt cell and its path filter both come FROM the
        // sink: the route stops when its sink halts, and the filter is
        // the sink's residual applied to this pattern — the
        // correspondences are established here, not by two caller-supplied
        // arguments that must happen to agree.
        let halt = sink.halt_cell();
        let mut filters = RouteFilters::split(path, &shape, sink.residual());
        // The route's per-relationship admission (ADR-0776): the
        // pattern's own rel predicates plus the lowerable clause folds,
        // compiled once with one memo. The lowered conjuncts leave the
        // re-formed path filter — the admission answers them per
        // relationship during the search, and the sink's residual still
        // re-applies every clause conjunct to each emitted row — so a
        // filter that lowers entirely serves a plain partition instead
        // of the filtered trail walk.
        let prepared = rel_admission::prepare(ctx, path, &shape, row, caches, filters.path.take());
        filters.path = prepared.filter;
        // One fact, one stage: the QPP decline and the arm decision both
        // read the post-lowering filter. (A quantified group cannot ride
        // the function spellings — validation rejects a quantified
        // pattern inside `shortestPath()`/`allShortestPaths()` — so a
        // fully-lowered filter with a QPP interior has no spelling
        // today; the gate reads the same fact the arm does regardless.)
        if shape.qpp_inner.is_some() && filters.path.is_some() {
            return None;
        }
        // A count selector under a whole-path predicate would have to
        // pick its `k` among the trails that satisfy it; the
        // length-class walk carries the per-relationship admission
        // (ADR-0776) but not a per-trail predicate, so enumeration
        // answers that shape.
        let arm = match (shape.selection.counted(), filters.path.is_some()) {
            (Some(_), true) => return None,
            (Some(keep), false) => PartitionArm::Counted(keep),
            (None, true) => PartitionArm::Filtered,
            (None, false) => PartitionArm::Plain,
        };
        let qpp_filters = shape
            .qpp_inner
            .as_ref()
            .map(|inner| Rc::new(QppFilters::prepare(ctx, inner)));
        let interior = qpp_filters
            .as_ref()
            .filter(|filters| !(filters.head.is_unconstrained() && filters.tail.is_unconstrained()))
            .map(|filters| {
                let filters = Rc::clone(filters);
                memoised_verdicts(move |id: NodeId| {
                    Ok(filters.head.admits(ctx, id, row)? && filters.tail.admits(ctx, id, row)?)
                })
            });
        let edges = shape
            .qpp_inner
            .as_ref()
            .filter(|inner| !inner.edge_where.is_empty())
            .map(|inner| {
                build_edge_admission(ctx, inner, shape.rel, row, caches.next_admission_id())
            });
        let rel = shape.rel;
        let search = Search {
            graph: ctx.graph,
            // LABS-801: the filter arrives resolved from the pattern-level
            // table; the clone shares its Arc, never re-resolves.
            types: shape.filter.types.clone(),
            dir: rel.direction,
            min: shape.min,
            max: shape.max.unwrap_or(u32::MAX),
            all: shape.selection.all(),
            skip: None,
            scratch: Default::default(),
            bfs: Some(&caches.bfs),
            interior,
            rels: prepared.admission,
            edges,
            is_reversed: false,
        };
        let route = Self {
            ctx,
            path,
            row,
            shape,
            search,
            filters,
            arm,
            halt,
            caches,
            qpp_filters,
            unbounded_cap: OnceCell::new(),
            path_rung: Cell::new(None),
            emitted: Cell::new(0),
        };
        // A predicate the search cannot decide against the rows it binds
        // enumerates instead (see `predicates_decidable`).
        route
            .filters
            .path
            .as_ref()
            .is_none_or(|filter| route.predicates_decidable(filter))
            .then_some(route)
    }

    /// The route's unbounded DFS cap, resolved once — the
    /// [`unbounded_dfs_cap`] value this route's filtered partitions read
    /// when the pattern is unbounded, under the match mode the guard
    /// admitted ([`Shape::match_mode`], the admission fact's one home,
    /// `route_shape`): the live rel count for DIFFERENT RELATIONSHIPS, the
    /// sound bound of a trail that never revisits a relationship.
    fn memoized_unbounded_cap(&self) -> u32 {
        *self
            .unbounded_cap
            .get_or_init(|| unbounded_dfs_cap(self.ctx.graph, self.shape.match_mode))
    }

    /// Whether an inline predicate filters this route's search — the
    /// arm's own fact ([`PartitionArm::Filtered`]), read through it so the
    /// selector+filter decision keeps its one home ([`Self::try_new`]'s
    /// match) and the fan drivers never re-derive it from the filter
    /// object.
    pub(super) fn filtered(&self) -> bool {
        matches!(self.arm, PartitionArm::Filtered)
    }

    /// The fan drivers' productivity fact, the one home of the rule
    /// [`retires`](super::far_set::retires) reads: a level produced a row
    /// (`emitted` grew past `before`) and may end a first-layer spelling —
    /// never the origins' own level (`own_level`: its depth-0 layer carries
    /// the origin's closed trails or zero-length path, which a shorter open
    /// trail still beats), and never a filtered route, whose shortest
    /// *satisfying* trail can be longer than the layer's depth.
    pub(super) fn productive(&self, own_level: bool, before: usize) -> bool {
        !own_level && !self.filtered() && self.emitted() > before
    }

    /// The deepest length a trail walk explores: the one GPM bound policy
    /// — a bounded pattern keeps its written bound, an unbounded one takes
    /// the engine's unbounded DFS cap (`unbounded_dfs_cap`), the same
    /// ceiling the GPM walk's two spellings read (`pattern_walk::
    /// hop_bounds_with` for the var-length rel, the quantifier's
    /// `unwrap_or_else` for the quantified element), so a walk explores to
    /// the same depth the enumeration fallback would. The cap arm runs only
    /// for an unbounded pattern, so a bounded one never pays the rel-table
    /// enumeration behind the memo.
    pub(super) fn walk_max(&self) -> u32 {
        self.shape
            .max
            .unwrap_or_else(|| self.memoized_unbounded_cap())
    }

    /// Push every selected row into `out` as it is bound: the row's
    /// anchoring, resolved once, picks the searches. A pattern whose
    /// minimum exceeds its maximum matches nothing. Declining is the
    /// constructor's job ([`Route::try_new`]), never the run's: once a
    /// route exists, every row it binds is pushed. The run stops early
    /// once the sink is halted.
    pub(super) fn run(&self, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        if self.search.min > self.search.max {
            return Ok(());
        }
        let anchor = self.anchor()?;
        #[cfg(test)]
        super::anchor::note_anchor(anchor.arm());
        match anchor {
            Anchor::Pair { starts, ends } => {
                self.each_of(starts.ids(), |s| {
                    self.each_of(ends.ids(), |e| self.pair_partition(s, e, out))
                })?;
            }
            Anchor::Fan { origins, way, far } => {
                self.fan_origins(&origins, way, far.as_ref(), out)?;
            }
            Anchor::Loop { starts } => {
                self.each_of(&starts, |s| self.self_partition(s, out))?;
            }
        };
        Ok(())
    }

    /// Whether the search can decide every predicate it must evaluate, against
    /// the rows it binds: the input row plus the pattern's own variables (the
    /// start, the relationship, the end and the path).
    ///
    /// A predicate that also reads a variable a *later* pattern in the same
    /// `MATCH` binds is not decidable while the search runs. The route would
    /// pick the trail it cannot check and the caller's later predicate pass
    /// would then reject that already-chosen answer, hiding a longer trail
    /// that satisfies it — so [`Self::run`] declines such a pattern to
    /// enumeration, which applies the predicate to the complete row instead of
    /// guessing at a partial one.
    fn predicates_decidable(&self, filter: &PathFilter<'_>) -> bool {
        let mut probe = self.row.clone();
        // Text render: the probe row's names are String.
        let element_names: Vec<String> = [
            self.shape.start.variable.as_ref(),
            self.shape.rel.variable.as_ref(),
            self.shape.end.variable.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|name| name.to_string())
        .collect();
        for name in element_names
            .into_iter()
            .chain(self.path.path_names().map(|name| name.to_string()))
        {
            if !probe.contains_key(&name) {
                probe.insert(name, Value::Null);
            }
        }
        filter.decidable_on(&probe)
    }

    fn node_ok(&self, id: NodeId, np: &NodePattern, row: &Row) -> Result<bool> {
        let ExecCtx { graph, params, .. } = self.ctx;
        node_ok(graph, id, np, row, params)
    }

    /// The route's one per-candidate loop: tick the statement's
    /// cancellation window, then drive the candidate. The loop
    /// anchor, the fan arms and the pair product all ride it.
    pub(super) fn each_of(
        &self,
        ids: &[NodeId],
        mut f: impl FnMut(NodeId) -> Result<()>,
    ) -> Result<()> {
        for &id in ids {
            if self.halted() {
                break;
            }
            self.ctx.graph.cancel_tick()?;
            f(id)?;
        }
        Ok(())
    }

    /// Whether the consumer needs no more rows — the one reader of the
    /// halt cell, consulted at the loop heads that fan out.
    pub(super) fn halted(&self) -> bool {
        self.halt.get()
    }

    /// The input row with the start node bound, or `None` when `id` fails
    /// the start pattern.
    pub(super) fn bind_start(&self, id: NodeId) -> Result<Option<Row>> {
        self.bind_candidate(id, self.shape.start)
    }

    /// The input row with `id` bound as the endpoint `np`, or `None` when
    /// `id` fails the pattern or its binding — the one admission-then-bind
    /// spelling the start partition and the endpoint listing share.
    pub(super) fn bind_candidate(&self, id: NodeId, np: &NodePattern) -> Result<Option<Row>> {
        if !self.node_ok(id, np, self.row)? {
            return Ok(None);
        }
        let mut row = self.row.clone();
        Ok(gpm_bind_node(self.ctx.graph, np, id, &mut row).then_some(row))
    }

    /// Both endpoints fixed, a real (s, e) pair: the pair search for
    /// single-path selectors, the bidirectional layered search for
    /// all-path ones.
    fn pair_partition(&self, s: NodeId, e: NodeId, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        let Some(srow) = self.bind_start(s)? else {
            return Ok(());
        };
        self.partition(
            s,
            e,
            &srow,
            out,
            Some(|s, e| {
                // A reachable end still takes the search below.
                if self.caches.reach.unreachable(&self.search, s, e)? {
                    return Ok(Vec::new());
                }
                self.search.pair_trails(s, e)
            }),
        )
    }

    /// The loop anchor's (s, s) partition: the start row, then the
    /// partition's own constructed trails (no source — the zero-length
    /// path at a zero bound, else the closed trails), never a search.
    fn self_partition(&self, s: NodeId, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        let Some(srow) = self.bind_start(s)? else {
            return Ok(());
        };
        self.partition(s, s, &srow, out, Self::no_pair_source())
    }

    /// The sourceless pair (the statically-known self-pair) — `None` for
    /// the pair source, typed once here: the fn pointer is never
    /// constructed or called, it only names the source type the self-pair
    /// carries none of.
    fn no_pair_source() -> Option<PairSource> {
        None
    }

    /// Emit the (s, e) partition of a row with the start bound: nothing
    /// when `e` fails the end pattern, else every trail `trails` holds for
    /// the pair — the s = e partition is [`Self::plain_partition`]'s.
    pub(super) fn partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        trails: Option<impl FnOnce(NodeId, NodeId) -> Result<Vec<Vec<RelId>>>>,
    ) -> Result<()> {
        if !self.node_ok(e, self.shape.end, srow)? {
            return Ok(());
        }
        if self.common_end_dropped(s, e, srow)? {
            return Ok(());
        }
        match self.arm {
            PartitionArm::Filtered => self.feasible_partition(s, e, srow, out),
            PartitionArm::Counted(keep) => k_select::select_k(self, (s, e), srow, keep, out),
            PartitionArm::Plain => self.plain_partition(s, e, srow, out, trails),
        }
    }

    pub(super) fn qpp_endpoints_admitted(&self, head_at: NodeId, tail_at: NodeId) -> Result<bool> {
        let Some(filters) = self.qpp_filters.as_ref() else {
            return Ok(true);
        };
        Ok(filters.head.admits(self.ctx, head_at, self.row)?
            && filters.tail.admits(self.ctx, tail_at, self.row)?)
    }

    /// The unselected partition: every trail the search holds between the
    /// pair, the zero-length path or the closed trails when `s = e`.
    fn plain_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        trails: Option<impl FnOnce(NodeId, NodeId) -> Result<Vec<Vec<RelId>>>>,
    ) -> Result<()> {
        if s == e && self.search.min == 0 {
            self.offer_trail(s, e, &[], srow, out)?;
            return Ok(());
        }
        if !self.qpp_endpoints_admitted(s, e)? {
            return Ok(());
        }
        let trails = if s == e {
            self.search.closed(s)?
        } else {
            match trails {
                Some(trails) => trails(s, e)?,
                None => return Err(Error::internal("a non-self partition has no trail source")),
            }
        };
        for trail in &trails {
            if self.halted() {
                break;
            }
            self.offer_trail(s, e, trail, srow, out)?;
        }
        Ok(())
    }

    /// 51N23 for the (s, e) partition: the spelling's runtime policy (a
    /// positive lower bound rejects a pair that resolves to one node; the
    /// zero-length path answers it when the bound is 0). `Ok(true)` when
    /// the policy would reject the pair but the MATCH's own WHERE drops it
    /// first, as live plans it ahead of the search — the partition emits
    /// nothing; the rejection itself is the `Err`.
    fn common_end_dropped(&self, s: NodeId, e: NodeId, srow: &Row) -> Result<bool> {
        let policy = self.shape.spelling.common_end_nodes();
        let Err(rejection) = policy.reject(s, e, self.search.min) else {
            return Ok(false);
        };
        if let Some(pair) = &self.filters.pair {
            if pair.drops(self.ctx, self.shape.end, e, srow)? {
                return Ok(true);
            }
        }
        Err(rejection)
    }

    /// The predicate-filtered partition: walk trails from `s` in ascending
    /// length and answer the first length at which one satisfies the
    /// filter. A `shortestPath` answers the first such trail; an
    /// all-shortest selector answers every satisfying trail of that
    /// length. This is the only place a shortest path is *chosen* against
    /// a predicate, so `WHERE NONE(n IN nodes(p) …)` no longer hides the
    /// longer path that satisfies it.
    fn feasible_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<()> {
        let max = self.walk_max();
        let mut walk = trail_walk::TrailWalk::new(self, s, e, srow);
        for length in self.shape.min..=max {
            // The halt fact, at the ladder head like the sibling ladders
            // (`each_of`, the trail loop, `select_k`): once the consumer
            // is answered, later lengths walk for nothing.
            if self.halted() {
                break;
            }
            if walk.any_of_length(length, out)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Bind one trail the way `match_gpm_path` does: start node,
    /// relationship list, end node, then the path. `None` when the end
    /// node's binding refuses the pattern.
    pub(super) fn bind_trail(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
    ) -> Option<Row> {
        let graph = self.ctx.graph;
        let mut row = srow.clone();
        if let Some(name) = &self.shape.rel.variable {
            // the one trail-to-list binding spelling
            // (`bind_rel_stub_list`) — the walk's var-length arm and the
            // classic walker's `bind_trail` read the same
            row.insert(name.to_string(), bind_rel_stub_list(graph, trail));
        }
        if let Some(inner) = &self.shape.qpp_inner {
            bind_qpp_inner(&mut row, graph, inner, s, trail);
        }
        if !gpm_bind_node(graph, self.shape.end, e, &mut row) {
            return None;
        }
        // the one path-name binding spelling — the path is built inside
        // the lazy value builder, so an anonymous pattern (no path
        // name) pays nothing for the materialization. The append
        // stamps the route's memoized rung (pattern_walk's
        // `memoized_path_rung`): every trail binds the same names
        // against the one input row.
        let rung = memoized_path_rung(&self.path_rung, &row, self.path);
        bind_path_names(&mut row, self.path, &rung, || {
            Value::from_path(path_from_trail(graph, s, trail))
        });
        Some(row)
    }

    /// Bind one selected trail and push it onto the result — the one
    /// "offer this trail" spelling, shared by the unfiltered partition walk
    /// and the predicate-filtered trail walk
    /// ([`super::trail_walk::TrailWalk`]): the cancellation tick, the
    /// binding, the route's own predicate gate when it has one (a filtered
    /// route accepts only a trail that satisfies it), and the push. Returns
    /// whether a row was offered.
    ///
    /// The gate reads `self.filters.path` rather than taking it as an argument:
    /// the route stores the one filter its search runs under, and a caller
    /// passing its own would be a second spelling of that fact.
    pub(super) fn offer_trail(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<bool> {
        self.ctx.graph.cancel_tick()?;
        let Some(row) = self.bind_trail(s, e, trail, srow) else {
            return Ok(false);
        };
        if let Some(filter) = &self.filters.path {
            if !filter.holds(self.ctx, &row)? {
                return Ok(false);
            }
        }
        out.offer(self.ctx, row, || trail.iter().copied().collect())?;
        self.emitted.set(self.emitted.get() + 1);
        Ok(true)
    }

    /// The rows this route has offered so far — the fan drivers' emission
    /// fact (see the `emitted` field).
    pub(super) fn emitted(&self) -> usize {
        self.emitted.get()
    }
}

/// Lazy bytecode state: unparsed constants until the first candidate
/// actually reaches this node's property evaluation, matching walker error
/// semantics when zero interior nodes are visited.
struct LazyBytecode {
    code: NodeBytecode,
    prep: Option<PreparedBytecode<'static>>,
}

impl LazyBytecode {
    fn new(code: NodeBytecode) -> Self {
        Self { code, prep: None }
    }

    fn admits(&mut self, ctx: ExecCtx<'_>, id: NodeId) -> Result<bool> {
        let prep = match &mut self.prep {
            Some(prep) => prep,
            slot @ None => {
                *slot = Some(self.code.clone().prepare_owned(ctx)?);
                slot.as_mut().expect("assigned above")
            }
        };
        prep.admits(ctx, id)
    }
}

enum InnerNodeFilter<'a> {
    Fast {
        labels: InternedLabels<'a>,
        bytecode: Option<Box<RefCell<LazyBytecode>>>,
    },
    Fallback(&'a NodePattern, Vec<&'a Expr>),
}

impl<'a> InnerNodeFilter<'a> {
    fn prepare(ctx: ExecCtx<'a>, node: &InnerNode<'a>) -> Self {
        #[cfg(test)]
        note_qpp_plan(node.plan.kind());
        match &node.plan {
            InnerPlan::LabelsOnly => Self::Fast {
                labels: InternedLabels::resolve(ctx, node.pattern),
                bytecode: None,
            },
            InnerPlan::Bytecode(code) => Self::Fast {
                labels: InternedLabels::resolve(ctx, node.pattern),
                bytecode: Some(Box::new(RefCell::new(LazyBytecode::new(code.clone())))),
            },
            InnerPlan::Fallback => Self::Fallback(node.pattern, node.extra_where.clone()),
        }
    }

    /// Whether this inner node filter imposes neither labels nor predicates,
    /// so every visible graph node traversed by the search is trivially admitted.
    fn is_unconstrained(&self) -> bool {
        matches!(
            self,
            Self::Fast {
                labels,
                bytecode: None,
            } if labels.is_empty()
        )
    }

    fn admits(&self, ctx: ExecCtx<'_>, id: NodeId, row: &Row) -> Result<bool> {
        match self {
            Self::Fast { labels, bytecode } => {
                if !labels.admits(ctx.graph, id) {
                    return Ok(false);
                }
                match bytecode {
                    Some(cell) => cell.borrow_mut().admits(ctx, id),
                    None => Ok(true),
                }
            }
            Self::Fallback(np, extra) => qpp_node_ok(ctx, id, np, extra, row),
        }
    }
}

/// Prepared boundary node filters for both endpoints of a 1-hop QPP unit.
struct QppFilters<'a> {
    head: InnerNodeFilter<'a>,
    tail: InnerNodeFilter<'a>,
}

impl<'a> QppFilters<'a> {
    fn prepare(ctx: ExecCtx<'a>, inner: &QppInner<'a>) -> Self {
        let head = InnerNodeFilter::prepare(ctx, &inner.head);
        let tail = InnerNodeFilter::prepare(ctx, &inner.tail);
        Self { head, tail }
    }
}

/// Bind group-variable lists for a 1-hop QPP's inner head and tail nodes along
/// `trail`.
fn bind_qpp_inner(
    row: &mut Row,
    graph: &ExecGraph<'_>,
    inner: &QppInner<'_>,
    s: NodeId,
    trail: &[RelId],
) {
    if inner.head.pattern.variable.is_none() && inner.tail.pattern.variable.is_none() {
        return;
    }
    let path = path_from_trail(graph, s, trail);
    let node_vals: Vec<Value> = path
        .nodes
        .into_iter()
        .map(|n| Value::Node(n.into()))
        .collect();
    let k = trail.len();
    let heads = &node_vals[..k];
    let tails = &node_vals[1..];
    for (var, slice) in [
        (inner.head.pattern.variable.as_ref(), heads),
        (inner.tail.pattern.variable.as_ref(), tails),
    ] {
        if let Some(var) = var {
            row.insert(var.to_string(), Value::List(slice.to_vec().into()));
        }
    }
}

/// Compile a 1-hop QPP's per-hop `WHERE` conjuncts into an [`EdgeAdmission`]
/// memoised by `(head_id, rid, tail_id)`.
fn build_edge_admission<'a>(
    ctx: ExecCtx<'a>,
    inner: &QppInner<'a>,
    rel: &'a RelPattern,
    row: &Row,
    id: u64,
) -> EdgeAdmission<'a> {
    let head_var = inner.head.pattern.variable.as_ref();
    let rel_var = rel.variable.as_ref();
    let tail_var = inner.tail.pattern.variable.as_ref();
    let row_invariant = inner.edge_where.iter().all(|expr| {
        if !crate::eval::row_stable(expr) {
            return false;
        }
        let mut vars = HashSet::new();
        expr_vars(expr, &mut vars);
        vars.iter().all(|name| {
            head_var.is_some_and(|v| v == name.as_str())
                || rel_var.is_some_and(|v| v == name.as_str())
                || tail_var.is_some_and(|v| v == name.as_str())
        })
    });
    let head_name = head_var.map(|v| v.to_string());
    let rel_name = rel_var.map(|v| v.to_string());
    let tail_name = tail_var.map(|v| v.to_string());
    let edge_where = inner.edge_where.clone();
    let base_row = row.clone();
    let memo = memoised_verdicts(move |(head_id, rid, tail_id): (NodeId, RelId, NodeId)| {
        let mut probe = base_row.clone();
        if let Some(ref name) = head_name {
            probe.insert(name.clone(), bind_node_stub(ctx.graph, head_id));
        }
        if let Some(ref name) = rel_name {
            probe.insert(name.clone(), bind_rel_stub(ctx.graph, rid));
        }
        if let Some(ref name) = tail_name {
            probe.insert(name.clone(), bind_node_stub(ctx.graph, tail_id));
        }
        conjuncts_hold(ctx.graph, &probe, &edge_where, ctx.params)
    });
    EdgeAdmission::new(
        Rc::new(move |head_id, rid, tail_id| memo((head_id, rid, tail_id))),
        row_invariant,
        id,
    )
}

/// Evaluate a 1-hop QPP inner node pattern (labels, property map, optional
/// inline `WHERE`, and any promoted QPP-level `WHERE` conjuncts) against `id`
/// using general tree evaluation.
fn qpp_node_ok(
    ctx: ExecCtx<'_>,
    id: NodeId,
    np: &NodePattern,
    extra: &[&Expr],
    row: &Row,
) -> Result<bool> {
    if !node_ok(ctx.graph, id, np, row, ctx.params)? {
        return Ok(false);
    }
    if np.where_clause.is_none() && extra.is_empty() {
        return Ok(true);
    }
    let mut probe = row.clone();
    if !gpm_bind_node(ctx.graph, np, id, &mut probe) {
        return Ok(false);
    }
    if let Some(where_expr) = &np.where_clause {
        if !predicate_holds(ctx.graph, &probe, where_expr, ctx.params)? {
            return Ok(false);
        }
    }
    conjuncts_hold(ctx.graph, &probe, extra, ctx.params)
}
