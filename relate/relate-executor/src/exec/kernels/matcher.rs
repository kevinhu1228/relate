//! The contracted kernels' structural matcher (ADR-0473): the plan-time
//! recognizer that decides, linear in pattern size, whether a `MATCH`
//! clause's patterns are one of the contracted families — and compiles
//! everything the kernel runs on. Everything it cannot prove it declines,
//! and the per-row walker keeps the clause unchanged, answers identical.
//!
//! The two traversal families (ADR-0473 §Decision):
//!
//! - **Unrolled fixed-k chain** — one pattern of 2..=4 fixed single hops
//!   with per-hop predicate programs. The planner has already oriented the
//!   path's selective end to `nodes[0]` (ADR-0218's `reverse_path`), so
//!   the kernel's scan segment sits there and the hops walk forward as
//!   written.
//! - **Hub-star** — exactly two patterns, each 1..=2 fixed single hops,
//!   sharing exactly one **hub** node variable at an end of both patterns
//!   (the q19/q01/q26 family), optionally sharing a **terminal** variable
//!   at the opposite ends (a bounded cycle — q30's shared creator). The
//!   kernel enumerates hub candidates and expands both sides per hub,
//!   intersecting locally.
//!
//! The scan-shaped single node is the third family, and it already runs as
//! the scan-filter chain (`exec/batch.rs`, LABS-359): the chain kernel's
//! scan segment is that chain over id slots, so what this matcher
//! recognizes is the two traversal families, each with its scan segment
//! inside.
//!
//! Structural proofs shared by both families ([`plain_pattern`]): no GPM
//! features, no named path, no var-length or quantified hop, static type
//! lists, and a static label conjunction per node.
//! Variable proofs: no repeated rel variable (the walker's pre-bound
//! reconciliation semantics), no node variable repetition beyond the
//! hub/terminal sharing the hub-star family is defined by. Predicate
//! proofs: every flattened `WHERE` conjunct references one pattern node
//! variable and compiles into `program` (`Prog::Cmp`, `Prog::Null`, or
//! `Prog::Bytecode`, ADR-0720).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use relate_ir::{
    pattern_node_anchor_variables, single_var_of, BinaryOp, Clause, Direction, Expr, MatchMode,
    NodePattern, PathPattern, PatternElement, RelPattern, UnaryOp,
};
use relate_names::SmallName;
use relate_planner::seed_on_rel_start;

use crate::row::Row;

use super::program::{compile_node, NodeTarget};

/// The most hops an exact `*k` pattern may unroll before declining to the
/// general walker or frontier NFA (guarding against OOM on massive `*1000000` hops).
pub(crate) const MAX_UNROLL_HOPS: usize = 32;

/// One matched family with everything its kernel runs on.
pub(crate) enum Contract<'a> {
    /// (a) The unrolled fixed-k chain — boxed: a contract is built once
    /// per clause and matched once, never in a hot loop, and the compiled
    /// programs carry `String`s and `Expr`s that dwarf the enum's tags.
    Chain(Box<Chain<'a>>),
}

impl Contract<'_> {
    /// The rung this contract runs (LABS-1117): the chain with its hop
    /// count. The one derivation both the runtime
    /// engagement record and the PROFILE fact read.
    pub(crate) fn rung(&self) -> crate::metrics::KernelRung {
        match self {
            Contract::Chain(chain) => crate::metrics::KernelRung::Chain {
                hops: chain.hops.len(),
            },
        }
    }
}

/// One hop of a kernel's walk: the rel pattern, the traversal direction in
/// the kernel's walk order, the target node's admission, and the
/// degree-estimator's facts (the hop's seed-side node pattern and whether
/// the driving end rides the rel's start side at this hop).
pub(crate) struct Hop<'a> {
    pub(crate) rel: &'a RelPattern,
    /// The traversal direction of this hop in walk order (a walk against
    /// the written direction flips it).
    pub(crate) traverse: Direction,
    /// The hop's arrival node (the end the walk arrives at).
    pub(crate) target: NodeTarget<'a>,
    /// The hop's seed-side node pattern (the end the walk leaves).
    pub(crate) seed: &'a NodePattern,
    /// Whether the driving seed rides the rel's start side at this hop —
    /// the degree estimator's one derived fact (LABS-426's tail choice).
    pub(crate) seed_on_start: bool,
    /// When Some(slot), the target node variable was already bound earlier in the
    /// same pattern at `slot`, making this hop an ExpandInto rather than an Expand.
    pub(crate) expand_into: Option<usize>,
}

impl Hop<'_> {
    /// This hop scaled from the driving end by the planner's degree tail:
    /// `rows` rows sitting at the hop's seed side become the hop's
    /// arrival-side row estimate. A hop the walk model cannot price (an
    /// untyped rel, an unlabeled seed side) rides the any-label tail
    /// instead of passing the rows through (LABS-991).
    pub(crate) fn scaled_from_seed(
        &self,
        rows: u128,
        stats: &dyn relate_planner::PatternStats,
    ) -> u128 {
        relate_planner::apply_hop_bound(rows, self.seed, self.rel, self.seed_on_start, stats)
    }
}

/// Comparison operator over two bound `NodeId` columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeSlotCmpOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
}

impl NodeSlotCmpOp {
    #[inline]
    pub(crate) const fn negate(self) -> Self {
        match self {
            Self::Eq => Self::Neq,
            Self::Neq => Self::Eq,
            Self::Lt => Self::Gte,
            Self::Lte => Self::Gt,
            Self::Gt => Self::Lte,
            Self::Gte => Self::Lt,
        }
    }

    #[inline]
    pub(crate) fn matches(self, a: relate_core::NodeId, b: relate_core::NodeId) -> bool {
        match self {
            Self::Eq => a == b,
            Self::Neq => a != b,
            Self::Lt => a < b,
            Self::Lte => a <= b,
            Self::Gt => a > b,
            Self::Gte => a >= b,
        }
    }
}

/// Cross-slot predicate evaluated over bound node columns in `MorselPipeline`
/// as soon as both referenced slots are populated.
#[derive(Clone, Copy)]
pub(crate) enum CrossSlotFilter<'a> {
    /// `a <> b` / `a = b`, `elementId(a) <> elementId(b)`, or `id(a) <op> id(b)`
    /// (including `NOT` wrappers) between two bound node slots.
    NodeSlotCmp {
        slot_a: usize,
        slot_b: usize,
        op: NodeSlotCmpOp,
    },
    /// 1-hop `(a)-[r:T]-(b)` / `EXISTS { (a)-[r:T]-(b) }` or its `NOT` negation
    /// between two bound node slots.
    EdgeExists {
        slot_a: usize,
        slot_b: usize,
        rel: &'a RelPattern,
        dir: Direction,
        node_a: &'a NodePattern,
        node_b: &'a NodePattern,
        /// `true` for `NOT (a)-[:T]-(b)` / `NOT EXISTS { ... }`.
        negated: bool,
    },
}

impl<'a> CrossSlotFilter<'a> {
    #[inline]
    pub(crate) fn slots(&self) -> [usize; 2] {
        match *self {
            Self::NodeSlotCmp { slot_a, slot_b, .. } | Self::EdgeExists { slot_a, slot_b, .. } => {
                [slot_a, slot_b]
            }
        }
    }

    #[inline]
    pub(crate) fn max_slot(&self) -> usize {
        let [a, b] = self.slots();
        a.max(b)
    }
}

/// The chain contract: the scan segment's subject plus the unrolled hops.
pub(crate) struct Chain<'a> {
    /// The scan segment's subject — `nodes[0]`, the planner-oriented
    /// selective end (ADR-0218's `reverse_path`).
    pub(crate) start: NodeTarget<'a>,
    /// Hops in walk order; hop `j`'s target is `nodes[j + 1]`.
    pub(crate) hops: Vec<Hop<'a>>,
    /// Cross-slot predicates (`a <> b`, `[NOT] (a)-[:T]-(b)`,
    /// `[NOT] EXISTS { (a)-[:T]-(b) }`) evaluated at the earliest stage where
    /// both referenced node slots are bound.
    pub(crate) cross_filters: Vec<CrossSlotFilter<'a>>,
}

/// Recognize a contracted family over the planned patterns — the
/// plan-time half of engagement (ADR-0473). `None` declines: the shape is
/// not one of the families, the driving row carries bindings (a mid-statement
/// clause keeps the walker's per-row semantics), or the mode is not
/// `DIFFERENT RELATIONSHIPS` (relationship uniqueness would not apply).
///
/// Linear in pattern size: one pass over nodes and rels per pattern, plus
/// one pass over the conjuncts. Nothing here reads the graph.
pub(crate) fn compile<'a>(
    patterns: &'a [PathPattern],
    match_mode: MatchMode,
    row: &Row,
    conjuncts: &'a [Expr],
) -> Option<Contract<'a>> {
    if match_mode != MatchMode::DifferentRelationships || !row.is_empty() {
        return None;
    }
    match patterns.len() {
        1 => compile_chain(&patterns[0], conjuncts).map(|c| Contract::Chain(Box::new(c))),
        _ => None,
    }
}

/// The rel-spelling facts the pattern gates share: no quantified
/// spelling, no inline property map, no inline `WHERE`. `plain_pattern`
/// declines var-length hops outright; `unroll_fixed` expands the exact
/// `*k` subset — both consult this one predicate for the spelling facts
/// they share, never a second derivation.
pub(crate) fn rel_plain(rel: &RelPattern) -> bool {
    !rel.quantified && rel.properties.is_none() && rel.where_clause.is_none()
}

/// The per-pattern proofs both families share. Every condition is a proof,
/// not a heuristic: a shape the kernels' loops cannot reproduce exactly
/// keeps the per-row walker.
fn plain_pattern(path: &PathPattern) -> Option<()> {
    // GPM-only features (path modes, selectors, pattern/element WHERE),
    // the shapes that clear the compact form, and named paths.
    if path.needs_gpm() || path.is_shortest_path_function || path.has_path_name() {
        return None;
    }
    if path.nodes.len() != path.rels.len() + 1 {
        return None;
    }
    for node in &path.nodes {
        // An inline element predicate is GPM (caught above; re-stated for
        // the compact form). A property map is compiled — the planner
        // folds every `WHERE var.key = value` into one, so declining maps
        // would decline the family's own queries. A label requirement the
        // retained list cannot serve by name keeps the walker's own
        // evaluation (`labels_serve_by_name`, the one decision `node_ok`'s
        // label arm reads).
        if node.where_clause.is_some() || !node.labels_serve_by_name() {
            return None;
        }
    }
    for rel in &path.rels {
        // Var-length and quantified hops keep the recursive walker; a
        // rel property map keeps the walker's `rel_edge_ok`; a non-1
        // bound is a quantified spelling; a type expression the
        // retained `types` list cannot serve alone — negated,
        // conjunctive, or wildcard type expressions — keeps the
        // walker's own `type_expr` evaluation. Disjunctive static
        // type lists (`[:A|B]`) are served directly by `rel.types`.
        // The quantifier invariant is the predicate's one spelling
        // (`is_single_fixed_hop` declines var-length and non-1 bounds
        // alike); `rel_plain` carries the property-map and inline-WHERE
        // facts, the type predicate the rest.
        if !rel_plain(rel) || !rel.types_are_complete_filter() || !rel.is_single_fixed_hop() {
            return None;
        }
    }
    Some(())
}

/// The patterns the chain count fold compiles: the lone pattern's
/// exact-`*k` unrolling ([`unroll_fixed`]) when it has one, the written
/// patterns otherwise. The count fold is the one consumer — the rows
/// kernel and the existence probe compile the written patterns, and the
/// `*k` spelling reaches only this fold; the caller holds the returned
/// value for the compile's lifetime.
pub(crate) fn chain_spelling(patterns: &[PathPattern]) -> Cow<'_, [PathPattern]> {
    let [only] = patterns else {
        return Cow::Borrowed(patterns);
    };
    unroll_fixed(only).map_or(Cow::Borrowed(patterns), |unrolled| {
        Cow::Owned(vec![unrolled])
    })
}

/// The pattern with every exact `*k` relationship spelled out as `k`
/// anonymous single hops (`(a)-[:R*3]->(b)` becomes
/// `(a)-[:R]->()-[:R]->()-[:R]->(b)`), or `None` when no relationship is
/// var-length or a spelling is not exactly unrollable: a named variable
/// (it binds a list), a property map or inline `WHERE` (the shared
/// `rel_plain` facts), a quantified, ranged or zero-length hop, or an
/// unrolled hop count past the chain bound. The unrolled pattern has the same
/// default-mode (trail) semantics — one relationship per hop, pairwise
/// distinct.
///
/// It lives here, beside [`rel_plain`] and [`plain_pattern`]: the three
/// are the pattern-spelling gates, and this one shares its rel-spelling
/// facts with the proof that declines var-length outright. Its consumer
/// is [`chain_spelling`], which preprocesses the exact-`*k` spelling
/// into a fixed-hop pattern for the chain count fold's compile —
/// `compile` itself never calls it. The walker-facing var-length semantics stay
/// `relate-front`'s `quantify_var_length` (ADR-0471), which lowers the
/// parser's spellings into these bounds.
pub(super) fn unroll_fixed(path: &PathPattern) -> Option<PathPattern> {
    if !path.rels.iter().any(|rel| rel.var_length) || path.rels.len() + 1 != path.nodes.len() {
        return None;
    }
    // The per-rel unroll counts, derived once: the total (not each `k`
    // alone: one fixed hop beside a `*4` unrolls past the bound a lone
    // `*4` does not) must land in the chain's own range — one gate
    // before any allocation.
    let copies: Vec<u32> = path.rels.iter().map(fixed_copies).collect::<Option<_>>()?;
    let total = copies
        .iter()
        .fold(0usize, |sum, &c| sum.saturating_add(c as usize));
    if !(1..=MAX_UNROLL_HOPS).contains(&total) {
        return None;
    }
    let mut nodes = vec![path.nodes[0].clone()];
    let mut rels = Vec::new();
    for ((rel, next), &count) in path.rels.iter().zip(&path.nodes[1..]).zip(&copies) {
        // `count - 1` anonymous hops, then the written end node — the
        // unrolled chain's real shape, no loop index special-casing the
        // last copy (`fixed_copies` guarantees `count >= 1`).
        let mut single = rel.clone();
        single.var_length = false;
        single.min_hops = 1;
        single.max_hops = Some(1);
        for _ in 0..count - 1 {
            rels.push(single.clone());
            nodes.push(NodePattern::anonymous());
        }
        rels.push(single);
        nodes.push(next.clone());
    }
    // The built pattern is closed with the same shape proof the compile
    // applies, so "unrolled implies chain-shaped" holds at the return,
    // never by the downstream compile's grace (no behaviour change:
    // `compile` already applies exactly this proof to this pattern).
    let mut elements = vec![PatternElement::Node(nodes[0].clone())];
    for (rel, node) in rels.iter().zip(&nodes[1..]) {
        elements.push(PatternElement::Relationship(rel.clone()));
        elements.push(PatternElement::Node(node.clone()));
    }
    let unrolled = PathPattern {
        elements,
        nodes,
        rels,
        ..path.clone()
    };
    plain_pattern(&unrolled).is_some().then_some(unrolled)
}

/// One rel's fixed-hop count when the spelling unrolls exactly: `k` for a
/// var-length hop, `1` for a fixed one, `None` for a spelling that does
/// not unroll — a zero-length hop (`*0`, which would unroll to nothing
/// and silently drop its end node's variable, labels and property map), a
/// named variable (it binds a list), a ranged hop (max not the exact
/// `k`), or the shared `rel_plain` facts.
fn fixed_copies(rel: &RelPattern) -> Option<u32> {
    if !rel.var_length {
        return Some(1);
    }
    let k = rel.min_hops;
    (k != 0 && rel.max_hops == Some(k) && rel.variable.is_none() && rel_plain(rel)).then_some(k)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeIdentityForm {
    Var,
    IdFn,
    ElementIdFn,
}

/// Extract a node variable from `v`, `id(v)`, or `elementId(v)` along with its
/// identity form so callers only equate matching forms (`a <> b`,
/// `id(a) <> id(b)`, `elementId(a) <> elementId(b)` — never mixed `id(a) <> b`).
fn node_identity_var(expr: &Expr) -> Option<(NodeIdentityForm, &SmallName)> {
    if let Expr::Variable(var) = expr {
        return Some((NodeIdentityForm::Var, var));
    }
    if let Some(var) = crate::exec::expr_safety::id_call_variable(expr) {
        return Some((NodeIdentityForm::IdFn, var));
    }
    if let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    {
        if name.with_str(|text| text.eq_ignore_ascii_case("elementid")) {
            if let [Expr::Variable(var)] = args.as_slice() {
                return Some((NodeIdentityForm::ElementIdFn, var));
            }
        }
    }
    None
}

/// Recognize a cross-slot predicate over already-bound node slots:
/// - `a <> b` / `a = b`, `id(a) <> id(b)`, `elementId(a) <> elementId(b)` (and `NOT` wrappers)
/// - `[NOT] (a)-[:T]-(b)` (`Expr::PatternPred`, anonymous relationship)
/// - `[NOT] EXISTS { (a)-[:T]-(b) }` (`Expr::ExistsSubquery`, anonymous relationship)
fn try_compile_cross_filter<'a>(
    conjunct: &'a Expr,
    node_var_slots: &BTreeMap<&SmallName, usize>,
) -> Option<CrossSlotFilter<'a>> {
    let mut expr = conjunct;
    let mut negated = false;
    while let Expr::Unary {
        op: UnaryOp::Not,
        expr: inner,
    } = expr
    {
        negated = !negated;
        expr = inner.as_ref();
    }

    if let Expr::Binary { op, left, right } = expr {
        let base_op = match op {
            BinaryOp::Eq => Some(NodeSlotCmpOp::Eq),
            BinaryOp::Neq => Some(NodeSlotCmpOp::Neq),
            BinaryOp::Lt => Some(NodeSlotCmpOp::Lt),
            BinaryOp::Lte => Some(NodeSlotCmpOp::Lte),
            BinaryOp::Gt => Some(NodeSlotCmpOp::Gt),
            BinaryOp::Gte => Some(NodeSlotCmpOp::Gte),
            _ => None,
        };
        if let (Some(base_op), Some((form_a, va)), Some((form_b, vb))) = (
            base_op,
            node_identity_var(left.as_ref()),
            node_identity_var(right.as_ref()),
        ) {
            let eq_only = matches!(base_op, NodeSlotCmpOp::Eq | NodeSlotCmpOp::Neq);
            // Bare node / `elementId` comparisons support `=` / `<>`;
            // integer `id(a) <op> id(b)` supports all six comparison ops in O(1).
            if form_a == form_b && (eq_only || form_a == NodeIdentityForm::IdFn) {
                let slot_a = *node_var_slots.get(va)?;
                let slot_b = *node_var_slots.get(vb)?;
                let cmp_op = if negated { base_op.negate() } else { base_op };
                return Some(CrossSlotFilter::NodeSlotCmp {
                    slot_a,
                    slot_b,
                    op: cmp_op,
                });
            }
        }
        return None;
    }

    let sub_path: &'a PathPattern = match expr {
        Expr::PatternPred { path } => path,
        Expr::ExistsSubquery { query } => {
            if !query.is_single_flat_part()
                || relate_planner::query_any_clause(query, &mut crate::exec::mutates_store)
            {
                return None;
            }
            let [Clause::Match {
                optional: false,
                patterns,
                where_clause: None,
                search: None,
                ..
            }] = query.parts[0].clauses.as_slice()
            else {
                return None;
            };
            let [path] = patterns.as_slice() else {
                return None;
            };
            path
        }
        _ => return None,
    };

    if sub_path.rels.len() != 1 || sub_path.nodes.len() != 2 || plain_pattern(sub_path).is_none() {
        return None;
    }
    let rel = &sub_path.rels[0];
    // Require an anonymous relationship so an outer entering-row binding
    // (e.g., `WITH x, r MATCH ... WHERE EXISTS { (a)-[r:R]->(b) }`) is never
    // silently ignored when `compile_chain` is called with pre-bound rows.
    if rel.variable.is_some() {
        return None;
    }
    let node_a = &sub_path.nodes[0];
    let node_b = &sub_path.nodes[1];
    // `plain_pattern(sub_path)` already enforced `where_clause.is_none()` and
    // `labels_serve_by_name()` (which implies static labels).
    if node_a.properties.is_some() || node_b.properties.is_some() {
        return None;
    }
    let slot_a = *node_var_slots.get(node_a.variable.as_ref()?)?;
    let slot_b = *node_var_slots.get(node_b.variable.as_ref()?)?;

    Some(CrossSlotFilter::EdgeExists {
        slot_a,
        slot_b,
        rel,
        dir: rel.direction,
        node_a,
        node_b,
        negated,
    })
}

struct PartitionedConjuncts<'a> {
    node_exprs: BTreeMap<SmallName, Vec<&'a Expr>>,
    cross_filters: Vec<CrossSlotFilter<'a>>,
}

/// Partition `WHERE` conjuncts into single-variable node predicates (compiled
/// into `NodeBytecode`, ADR-0720) and cross-slot predicates (`CrossSlotFilter`).
/// Any conjunct fitting neither declines (`None`), keeping the per-row walker.
fn partition_conjuncts<'a>(
    node_var_slots: &BTreeMap<&SmallName, usize>,
    conjuncts: &'a [Expr],
) -> Option<PartitionedConjuncts<'a>> {
    let mut node_exprs: BTreeMap<SmallName, Vec<&'a Expr>> = BTreeMap::new();
    let mut cross_filters: Vec<CrossSlotFilter<'a>> = Vec::new();
    for conjunct in conjuncts {
        if let Some(filter) = try_compile_cross_filter(conjunct, node_var_slots) {
            cross_filters.push(filter);
            continue;
        }
        let var = single_var_of(conjunct)?;
        if !node_var_slots.contains_key(&var) {
            return None;
        }
        node_exprs.entry(var).or_default().push(conjunct);
    }
    Some(PartitionedConjuncts {
        node_exprs,
        cross_filters,
    })
}

/// The set of node variable names across `patterns`.
fn node_var_set(patterns: &[PathPattern]) -> HashSet<SmallName> {
    patterns
        .iter()
        .flat_map(pattern_node_anchor_variables)
        .collect()
}

/// No rel variable repeats — within a pattern (the walker's pre-bound
/// reconciliation in `bind_trail`), across the pair (the same
/// reconciliation), or against any node variable. A named rel binds one
/// relationship; the kernels bind one rel per hop and cannot reproduce a
/// repeated name's reconciliation.
fn rel_vars_unique(patterns: &[PathPattern]) -> bool {
    let mut seen: HashSet<&SmallName> = HashSet::new();
    let node_vars = node_var_set(patterns);
    for path in patterns {
        for rel in &path.rels {
            if let Some(var) = rel.variable.as_ref() {
                if !seen.insert(var) || node_vars.contains(var) {
                    return false;
                }
            }
        }
    }
    true
}

/// The chain family: one pattern, fixed single hops (k >= 1), every
/// node variable occurring at most once per slot or repeating an earlier slot (cycles / ExpandInto),
/// every conjunct compiled.
pub(crate) fn compile_chain<'a>(path: &'a PathPattern, conjuncts: &'a [Expr]) -> Option<Chain<'a>> {
    plain_pattern(path)?;
    if path.rels.is_empty() || path.rels.len() > MAX_UNROLL_HOPS {
        return None;
    }
    // Track node variable bindings: a variable repeating an earlier node
    // is an ExpandInto hop targeting that earlier node slot.
    let mut node_var_slots: BTreeMap<&SmallName, usize> = BTreeMap::new();
    if let Some(var) = path.nodes[0].variable.as_ref() {
        node_var_slots.insert(var, 0);
    }
    let mut expand_intos: Vec<Option<usize>> = Vec::with_capacity(path.rels.len());
    for (j, node) in path.nodes[1..].iter().enumerate() {
        if let Some(var) = node.variable.as_ref() {
            if let Some(&prev_slot) = node_var_slots.get(var) {
                expand_intos.push(Some(prev_slot));
            } else {
                node_var_slots.insert(var, j + 1);
                expand_intos.push(None);
            }
        } else {
            expand_intos.push(None);
        }
    }
    if !rel_vars_unique(std::slice::from_ref(path)) {
        return None;
    }
    let PartitionedConjuncts {
        node_exprs: grouped,
        cross_filters,
    } = partition_conjuncts(&node_var_slots, conjuncts)?;
    let start = compile_node(&path.nodes[0], &grouped)?;
    let hops = path
        .rels
        .iter()
        .enumerate()
        .map(|(j, rel)| {
            Some(Hop {
                rel,
                // The chain walks the pattern as written, from the
                // planner-oriented selective end.
                traverse: rel.direction,
                target: compile_node(&path.nodes[j + 1], &grouped)?,
                seed: &path.nodes[j],
                seed_on_start: seed_on_rel_start(rel, false),
                expand_into: expand_intos[j],
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Chain {
        start,
        hops,
        cross_filters,
    })
}

fn push_missing<T: PartialEq + Clone>(dst: &mut Vec<T>, src: &[T]) {
    for item in src {
        if !dst.contains(item) {
            dst.push(item.clone());
        }
    }
}

pub(crate) fn merge_nodes(
    n0: &relate_ir::NodePattern,
    n1: &relate_ir::NodePattern,
) -> Option<relate_ir::NodePattern> {
    if n0.where_clause.is_some() || n1.where_clause.is_some() {
        return None;
    }
    let properties = match (&n0.properties, &n1.properties) {
        (None, None) => None,
        (Some(p), None) => Some(p.clone()),
        (None, Some(p)) => Some(p.clone()),
        (Some(_), Some(_)) => return None,
    };
    let mut labels = n0.labels.clone();
    push_missing(&mut labels, &n1.labels);
    let mut prop_keys = n0.prop_keys.clone();
    push_missing(&mut prop_keys, &n1.prop_keys);
    let label_expr = match (&n0.label_expr, &n1.label_expr) {
        (None, None) => None,
        (Some(e), None) => Some(e.clone()),
        (None, Some(e)) => Some(e.clone()),
        (Some(e0), Some(e1)) if e0 == e1 => Some(e0.clone()),
        (Some(e0), Some(e1)) => Some(relate_ir::LabelExpr::And(vec![e0.clone(), e1.clone()])),
    };
    Some(relate_ir::NodePattern {
        variable: n0.variable.clone().or_else(|| n1.variable.clone()),
        labels,
        label_expr,
        properties,
        prop_keys,
        where_clause: None,
        force_scan: n0.force_scan || n1.force_scan,
    })
}

/// Merge two comma-separated 1-hop patterns sharing a single join node into one
/// 2-hop linear `PathPattern` for chain matching and degree-product folding.
pub(crate) fn merge_two_one_hop_patterns(
    patterns: &[relate_ir::PathPattern],
) -> Option<relate_ir::PathPattern> {
    if patterns.len() != 2 {
        return None;
    }
    let p0 = &patterns[0];
    let p1 = &patterns[1];
    if p0.rels.len() != 1 || p1.rels.len() != 1 || p0.nodes.len() != 2 || p1.nodes.len() != 2 {
        return None;
    }
    let n0_0 = p0.nodes[0].variable.as_ref();
    let n0_1 = p0.nodes[1].variable.as_ref();
    let n1_0 = p1.nodes[0].variable.as_ref();
    let n1_1 = p1.nodes[1].variable.as_ref();

    let m_00 = n0_0.is_some() && n0_0 == n1_0;
    let m_01 = n0_0.is_some() && n0_0 == n1_1;
    let m_10 = n0_1.is_some() && n0_1 == n1_0;
    let m_11 = n0_1.is_some() && n0_1 == n1_1;

    if (m_00 as usize + m_01 as usize + m_10 as usize + m_11 as usize) != 1 {
        return None;
    }

    if m_10 {
        let shared = merge_nodes(&p0.nodes[1], &p1.nodes[0])?;
        let mut merged = p0.clone();
        merged.elements.clear();
        merged.nodes[1] = shared;
        merged.nodes.push(p1.nodes[1].clone());
        merged.rels.push(p1.rels[0].clone());
        return Some(merged);
    }
    if m_11 {
        let shared = merge_nodes(&p0.nodes[1], &p1.nodes[1])?;
        let mut merged = p0.clone();
        merged.elements.clear();
        merged.nodes[1] = shared;
        merged.nodes.push(p1.nodes[0].clone());
        let mut r1 = p1.rels[0].clone();
        r1.direction = r1.direction.flip();
        merged.rels.push(r1);
        return Some(merged);
    }
    if m_00 {
        let shared = merge_nodes(&p0.nodes[0], &p1.nodes[0])?;
        let mut merged = relate_ir::PathPattern {
            nodes: vec![p0.nodes[1].clone(), shared, p1.nodes[1].clone()],
            rels: vec![
                {
                    let mut r0 = p0.rels[0].clone();
                    r0.direction = r0.direction.flip();
                    r0
                },
                p1.rels[0].clone(),
            ],
            ..p0.clone()
        };
        merged.elements.clear();
        return Some(merged);
    }
    if m_01 {
        let shared = merge_nodes(&p0.nodes[0], &p1.nodes[1])?;
        let mut merged = p1.clone();
        merged.elements.clear();
        merged.nodes[1] = shared;
        merged.nodes.push(p0.nodes[1].clone());
        merged.rels.push(p0.rels[0].clone());
        return Some(merged);
    }
    None
}
