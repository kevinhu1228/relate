//! The plan-tree probe family: the shared accessor for a statement's
//! plan tree, the one metric unpack, and the one `walk` descent with
//! every probe a policy over it — a first match, a projection, a
//! collect, a fold. One helper family per file, one public path
//! (`common::plan::…`, the `common::store` precedent); the module's
//! `pub fn`s are the member list.

/// The plan tree an `EXPLAIN`/`PROFILE` statement stamps on its result —
/// the shared guarded accessor: the per-test files never re-spell
/// `plan_root().expect(…)`.
pub fn plan(result: &relate::QueryResult) -> &relate::PlanNode {
    result
        .plan_root()
        .expect("an EXPLAIN/PROFILE statement stamps its plan tree")
}

/// The clause metrics a node recorded, if it stamped any — the one
/// metric unpack every metric-reading probe in this family routes
/// through (`rung`, `tree_metric`, and the per-node metric predicates
/// the plan-shape tests ask), never an inline `metrics.as_ref()` chain.
pub fn metrics(node: &relate::PlanNode) -> Option<&relate::ClauseMetrics> {
    node.metrics.as_ref()
}

/// The one descent: visits `node` and its descendants pre-order, `f`
/// returning `false` to stop the walk. Every query in this family is a
/// policy over this walk — the queries below are the three protocols
/// (first match, collect, fold) and every future probe adds a policy,
/// never a recursion.
fn walk<'a>(node: &'a relate::PlanNode, f: &mut impl FnMut(&'a relate::PlanNode) -> bool) -> bool {
    if !f(node) {
        return false;
    }
    node.children.iter().all(|child| walk(child, f))
}

/// The first (pre-order) node satisfying `predicate` — first-match
/// over [`walk`], the projection twin's `bool` spelling: `find_node`
/// by operator name, `served` by its rung metric.
pub fn find_node_where<'a>(
    node: &'a relate::PlanNode,
    predicate: impl Fn(&relate::PlanNode) -> bool,
) -> Option<&'a relate::PlanNode> {
    find_map_node(node, |node: &'a relate::PlanNode| {
        predicate(node).then_some(node)
    })
}

/// The first (pre-order) projection a node's `of` yields — the
/// projection-taking probe every first-match read descends through
/// (`find_node_where` is its `bool` spelling): the projection runs once
/// per matching node, never twice, and may capture — no `Copy` bound,
/// the walk's closure borrows it.
pub fn find_map_node<'a, T>(
    node: &'a relate::PlanNode,
    of: impl Fn(&'a relate::PlanNode) -> Option<T>,
) -> Option<T> {
    let mut found = None;
    // The projection runs once per visited node: `walk` stops the
    // moment this returns `false`, so a hit ends the descent.
    walk(node, &mut |node: &'a relate::PlanNode| {
        found = of(node);
        found.is_none()
    });
    found
}

/// The first node with the given operator name, pre-order — the shared
/// fixture for pinning an affected operator in a plan tree (ADR-0359:
/// the engine emits the tree only, so assertions target operators, not
/// rendered lines); a predicate over [`find_node_where`].
pub fn find_node<'a>(node: &'a relate::PlanNode, operator: &str) -> Option<&'a relate::PlanNode> {
    find_node_where(node, |node| node.operator == operator)
}

/// Every node satisfying `predicate`, pre-order — collect over
/// [`walk`], the predicate-taking twin of [`find_node_where`] the
/// family's module doc promises: a new collect probe adds a predicate,
/// never another recursion.
pub fn find_nodes_where<'a>(
    node: &'a relate::PlanNode,
    predicate: impl Fn(&relate::PlanNode) -> bool,
) -> Vec<&'a relate::PlanNode> {
    let mut collected = Vec::new();
    walk(node, &mut |node: &'a relate::PlanNode| {
        if predicate(node) {
            collected.push(node);
        }
        true
    });
    collected
}

/// Every node with the given operator name, pre-order — the shared
/// fixture for counting a statement's occurrences of an operator;
/// [`find_nodes_where`] by operator name.
pub fn find_nodes<'a>(node: &'a relate::PlanNode, operator: &str) -> Vec<&'a relate::PlanNode> {
    find_nodes_where(node, |node| node.operator == operator)
}

/// The operator whose metrics record a rung, at any depth — the clause
/// a kernel or the walker served: [`find_node_where`] over the rung
/// fact. The one rung probe; the value every caller wants is
/// [`rung`].
pub fn served(node: &relate::PlanNode) -> Option<&relate::PlanNode> {
    find_node_where(node, |node| rung(node).is_some())
}

/// The rung a clause's operator recorded — the typed reader every
/// PROFILE plan-shape assertion reads, never an unpacked metric chain.
pub fn rung(node: &relate::PlanNode) -> Option<relate::KernelRung> {
    metrics(node).and_then(|m| m.kernel)
}

/// One plan-tree metric, folded: `of` over every node's stamped
/// metrics, summed — a whole statement's store work, for shapes too
/// small to pin per operator. An unstamped node (a never-executed arm)
/// contributes zero: it did no work.
pub fn tree_metric(node: &relate::PlanNode, of: impl Fn(&relate::ClauseMetrics) -> u64) -> u64 {
    let mut total = 0;
    walk(node, &mut |node| {
        total += metrics(node).map_or(0, &of);
        true
    });
    total
}
