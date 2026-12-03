//! The pattern model: [`PathPattern`] and the element vocabulary it is
//! built from ([`NodePattern`], [`RelPattern`],
//! [`QuantifiedPathPattern`], [`PatternElement`]) and the match/path
//! modes and selectors; the label expression vocabulary
//! ([`LabelExpr`]) lives in [`super::label_expr`] and the type
//! expressions ([`TypeExpr`]) in [`super::expr`], beside the `Expr`
//! variants that carry them. Split from [`super`] so the
//! statement/clause vocabulary and the pattern vocabulary stay one
//! concern per file; [`super`] re-exports every item, so the public
//! path is unchanged (`ast::call` and `ast::expr` set the same
//! precedent).

use relate_names::{NamedToken, SmallName};

use super::label_expr::{DisjunctionArms, LabelExpr};
use super::{Clause, Expr};

/// The entry of `name` in a [`NamedToken`] list (a pattern's labels, types
/// or `prop_keys`); a name the list does not spell reads by name
/// (`Token::Unresolved`).
pub fn named_token(list: &[NamedToken], name: &str) -> NamedToken {
    list.iter()
        .find(|(known, _)| *known == name)
        .cloned()
        .unwrap_or_else(|| relate_names::unresolved(SmallName::from_name(name)))
}

/// The token of the pattern-map key `name` from a pattern's `prop_keys`
/// ([`named_token`] over that list).
pub fn pattern_prop_key(keys: &[NamedToken], name: &str) -> NamedToken {
    named_token(keys, name)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PathPattern {
    /// Named path: `MATCH p = (a)-[]->(b)`.
    pub variable: Option<SmallName>,
    /// A second name bound to the same path value when the path's whole body
    /// is a named parenthesized group (`MATCH p = ANY SHORTEST
    /// (q = (a)-[]->(b))`). The executor binds it beside [`Self::variable`].
    pub subpath_variable: Option<SmallName>,
    /// Synthetic integer variable bound to the path's traversed hop count when
    /// the planner proves only `length(p)` / `size(relationships(p))` /
    /// `size(nodes(p))` is ever read from the path. Boxed to keep `PathPattern`
    /// (and `Expr` variants carrying it) compact.
    pub length_variable: Option<Box<SmallName>>,
    /// Lossless GPM element sequence. Empty only for legacy callers that
    /// construct the compact `nodes`/`rels` representation directly.
    pub elements: Vec<PatternElement>,
    pub nodes: Vec<NodePattern>,
    pub rels: Vec<RelPattern>,
    pub where_clause: Option<Box<Expr>>,
    pub mode: Option<PathMode>,
    pub selector: Option<PathSelector>,
    pub is_shortest_path_function: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PatternElement {
    Node(NodePattern),
    Relationship(RelPattern),
    Quantified(QuantifiedPathPattern),
}

impl PathPattern {
    /// Whether node `np` of this CREATE/MERGE path is a *reference* to an
    /// existing binding of its name instead of a fresh declaration. Only a
    /// bare variable beside a relationship reuses (`(a)-[:R]->(b)`, the
    /// openCypher `(n)-[:R]->(n)` rows); a standalone node, or one that adds
    /// labels or properties, declares — and when an enclosing scope bound
    /// the name (a `FOREACH` body), the declaration shadows it. The one rule
    /// the planner's CREATE binder and the executor's materializer share.
    pub fn node_reuses_binding(&self, np: &NodePattern) -> bool {
        !self.rels.is_empty() && !np.declares_shape()
    }

    /// The names this pattern binds its path value under, in declaration
    /// order: the outer path variable, then a named parenthesized subpath.
    /// The one enumeration every binder, scope walk and variable collector
    /// consults — the two names name the same path value.
    pub fn path_names(&self) -> impl Iterator<Item = &SmallName> {
        [self.variable.as_ref(), self.subpath_variable.as_ref()]
            .into_iter()
            .flatten()
    }

    /// The pattern's boundary node patterns: the first and last elements,
    /// when both are nodes. The one endpoint read every boundary consumer
    /// (the frontier compile, the shortest-path static common-end rule)
    /// consults; `None` for any other element sequence.
    pub fn boundary_nodes(&self) -> Option<(&NodePattern, &NodePattern)> {
        match (self.elements.first(), self.elements.last()) {
            (Some(PatternElement::Node(start)), Some(PatternElement::Node(end))) => {
                Some((start, end))
            }
            _ => None,
        }
    }

    /// Every relationship variable the pattern binds, in element order,
    /// recursing into quantified groups. Both views are consulted: the
    /// compact `rels` view retains a var-length relationship's name, while
    /// the GPM `elements` view quantifies it.
    pub fn relationship_variables(&self) -> impl Iterator<Item = &SmallName> {
        let mut names: Vec<&SmallName> = Vec::new();
        collect_element_rel_vars(&self.elements, &mut names);
        for rel in &self.rels {
            if let Some(name) = rel.variable.as_ref() {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        names.into_iter()
    }

    /// Whether the pattern binds a full path value under any of its names
    /// (the outer path variable or a named parenthesized subpath).
    pub fn binds_path_value(&self) -> bool {
        self.path_names().next().is_some()
    }

    /// Whether the pattern binds a path-level variable (a full path value
    /// or a length-only variable).
    pub fn has_path_name(&self) -> bool {
        self.binds_path_value() || self.length_variable.is_some()
    }

    /// Whether `nodes`/`rels` and `elements` are in 1-to-1 alternating
    /// correspondence (no quantified elements, no path mode, selector, or
    /// path-level `WHERE`). True for plain patterns and for fixed-length
    /// patterns whose only GPM feature is inline node/relationship `WHERE`
    /// predicates — allowing `WHERE` folding and orientation reversal while
    /// keeping `nodes`/`rels` and `elements` in sync.
    pub fn has_compact_alternating_elements(&self) -> bool {
        let f = self.classify_features();
        !f.path_level_gpm && f.compact_alternating
    }

    /// Rebuild `self.elements` from `self.nodes` and `self.rels` when the
    /// pattern carries an alternating element list.
    pub fn rebuild_elements(&mut self) {
        if self.elements.is_empty() {
            return;
        }
        let mut elements = Vec::with_capacity(self.nodes.len() + self.rels.len());
        let mut rels = self.rels.iter().cloned();
        for node in &self.nodes {
            elements.push(PatternElement::Node(node.clone()));
            if let Some(rel) = rels.next() {
                elements.push(PatternElement::Relationship(rel));
            }
        }
        self.elements = elements;
    }

    /// Whether this path must be matched by the GPM engine rather than the
    /// compact node/rel walker: either the compact `nodes`/`rels`
    /// representation was cleared at lowering (non-alternating or quantified
    /// element sequence), or GPM-only features are present (path mode, path
    /// selector, path-level or element-level predicates).
    pub fn needs_gpm(&self) -> bool {
        let f = self.classify_features();
        f.path_level_gpm || !f.compact_alternating || f.inline_where
    }

    fn classify_features(&self) -> PatternFeatures {
        let path_level_gpm = self.nodes.is_empty()
            || self.mode.is_some()
            || self.selector.is_some()
            || self.where_clause.is_some();
        let compact_alternating = self.elements.is_empty()
            || (self.elements.len() == self.nodes.len() + self.rels.len()
                && self
                    .elements
                    .iter()
                    .enumerate()
                    .all(|(i, element)| match element {
                        PatternElement::Node(_) => i % 2 == 0,
                        PatternElement::Relationship(rel) => i % 2 == 1 && !rel.quantified,
                        PatternElement::Quantified(_) => false,
                    }));
        let inline_where = self.elements.iter().any(|element| match element {
            PatternElement::Node(node) => node.where_clause.is_some(),
            PatternElement::Relationship(rel) => rel.where_clause.is_some(),
            PatternElement::Quantified(_) => false,
        }) || self.nodes.iter().any(|n| n.where_clause.is_some())
            || self.rels.iter().any(|r| r.where_clause.is_some());
        PatternFeatures {
            path_level_gpm,
            compact_alternating,
            inline_where,
        }
    }
}

/// A one-node, relationship-free pattern whose node is the whole node
/// population ([`PathPattern::whole_population_node`]). The path variable
/// and the `USING SCAN` flag are facets the caller reads or refuses: the
/// executor's counts ignore both, the planner's scan-order rewrite
/// refuses both.
#[derive(Debug, Clone, Copy)]
pub struct WholePopulationNode<'a> {
    pub variable: &'a SmallName,
    /// The pattern's own path variable (`p = (n)`), if any.
    pub path_variable: Option<&'a SmallName>,
    /// `USING SCAN` on the node.
    pub force_scan: bool,
}

impl PathPattern {
    /// The whole-population node of a one-node, relationship-free pattern
    /// the compact walker owns (no [`Self::needs_gpm`] feature) whose node
    /// is named and [unconstrained](NodePattern::is_unconstrained). `None`
    /// for an anonymous node and every other shape.
    pub fn whole_population_node(&self) -> Option<WholePopulationNode<'_>> {
        let ([node], true) = (&self.nodes[..], self.rels.is_empty()) else {
            return None;
        };
        if self.needs_gpm() || !node.is_unconstrained() {
            return None;
        }
        Some(WholePopulationNode {
            variable: node.variable.as_ref()?,
            path_variable: self.variable.as_ref(),
            force_scan: node.force_scan,
        })
    }
}

/// A plain `MATCH` clause ([`Clause::plain_match`]): its patterns, and
/// whether it carries `USING INDEX` / `USING JOIN` hints (a facet: the
/// executor's recognizers ignore hints, the scan-order rewrite refuses them).
#[derive(Debug, Clone, Copy)]
pub struct PlainMatch<'a> {
    pub patterns: &'a [PathPattern],
    pub hinted: bool,
}

impl Clause {
    /// The clause-level plain-`MATCH` gate: a non-optional `MATCH` in the
    /// default relationship mode, no `WHERE`, no `SEARCH`. The pattern-level
    /// gates stay with each caller.
    pub fn plain_match(&self) -> Option<PlainMatch<'_>> {
        let Clause::Match {
            optional: false,
            match_mode: MatchMode::DifferentRelationships,
            patterns,
            where_clause: None,
            search: None,
            using_index,
            using_join,
        } = self
        else {
            return None;
        };
        Some(PlainMatch {
            patterns,
            hinted: !using_index.is_empty() || !using_join.is_empty(),
        })
    }
}

#[derive(Clone, Copy)]
struct PatternFeatures {
    path_level_gpm: bool,
    compact_alternating: bool,
    inline_where: bool,
}

/// Collect the relationship variables of a pattern element list, recursing
/// into quantified groups ([`PathPattern::relationship_variables`]).
fn collect_element_rel_vars<'a>(elements: &'a [PatternElement], out: &mut Vec<&'a SmallName>) {
    for element in elements {
        match element {
            PatternElement::Relationship(rel) => {
                if let Some(name) = rel.variable.as_ref() {
                    if !out.contains(&name) {
                        out.push(name);
                    }
                }
            }
            PatternElement::Quantified(qpp) => collect_element_rel_vars(&qpp.elements, out),
            PatternElement::Node(_) => {}
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuantifiedPathPattern {
    pub subpath_variable: Option<SmallName>,
    pub elements: Vec<PatternElement>,
    pub where_clause: Option<Expr>,
    pub min: u32,
    pub max: Option<u32>,
}

impl QuantifiedPathPattern {
    /// The inner rel when this element is exactly a quantified var-length
    /// relationship — one plain one-hop rel between two implicit anonymous
    /// boundary nodes, no subpath variable, no group predicate: the form
    /// every `-[r:T*m..n]-` spelling lowers to (LABS-661), with the hop
    /// bounds on the quantifier (`min`/`max`). The rel's `quantified`
    /// marker (the postfix `->{m,n}` spelling's origin, carrying its
    /// per-edge inline-WHERE semantics) does not change the shape. Any
    /// other quantified shape (a parenthesized group with named inner
    /// elements) answers `None`. The one decoder for this shape — the
    /// shortest-route guard, the plan-text renderer, and the group-name
    /// origin rules all consult it.
    pub fn implicit_var_length_rel(&self) -> Option<&RelPattern> {
        if self.subpath_variable.is_some() || self.where_clause.is_some() {
            return None;
        }
        let [PatternElement::Node(head), PatternElement::Relationship(rel), PatternElement::Node(tail)] =
            self.elements.as_slice()
        else {
            return None;
        };
        let implicit = |node: &NodePattern| {
            node.variable.is_none()
                && node.labels.is_empty()
                && node.label_expr.is_none()
                && node.properties.is_none()
                && node.where_clause.is_none()
        };
        if !implicit(head) || !implicit(tail) || rel.var_length {
            return None;
        }
        Some(rel)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    #[default]
    DifferentRelationships,
    RepeatableElements,
}

/// The label-scan shape a node pattern's funnel serves, classified
/// once by [`NodePattern::label_scan`]: the shapes are exclusive (a
/// static conjunction never carries the `Or` the disjunction arms
/// read), so every scan dispatch reads this, never two re-asked
/// accessors.
pub enum LabelScanShape<'a> {
    /// A static conjunction the retained `labels` list serves by name.
    Conjunction,
    /// A disjunction fold, its per-arm views.
    Disjunction(DisjunctionArms<'a>),
    /// Neither shape — the all-nodes tail answers, the per-candidate
    /// check filtering later.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathMode {
    Walk,
    Trail,
    Acyclic,
    Simple,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathCount {
    Literal(u32),
    Parameter(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PathSelector {
    All,
    Any(Option<PathCount>),
    AnyShortest,
    AllShortest,
    Shortest {
        count: Option<PathCount>,
        group: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodePattern {
    pub variable: Option<SmallName>,
    /// The operand names of the pattern's static label conjunction,
    /// derived from `label_expr` at lowering by
    /// [`LabelExpr::static_conjunction_labels`] (and merged, not
    /// rebuilt, when comma-separated MATCH parts merge their nodes) —
    /// each name beside its token (`Unresolved` until planning
    /// resolves the pattern against a store, ADR-0541).
    ///
    /// An empty list means the expression names no labels, or the
    /// expression is not a static conjunction (a disjunction,
    /// negation, wildcard or dynamic keeps its shape only in
    /// `label_expr`); a consumer that must tell the two apart — or
    /// must know whether the list alone can serve the requirement —
    /// reads [`labels_serve_by_name`](Self::labels_serve_by_name), and
    /// one that needs the expression's own shape reads `label_expr`.
    pub labels: Vec<NamedToken>,
    /// Complete CIP-14/CIP-156 label expression.
    pub label_expr: Option<LabelExpr>,
    pub properties: Option<Expr>,
    /// The literal keys of `properties`, each beside its token
    /// (`Unresolved` until planning resolves them, ADR-0541). A key the
    /// map does not spell literally has no entry here and reads by name.
    pub prop_keys: Vec<NamedToken>,
    pub where_clause: Option<Expr>,
    /// `USING SCAN <var>:<Label>`: candidate selection must take the
    /// label scan, never an index seek. Unlike the other hints this is not
    /// merely a plan preference — an indexed equality seek and a scan
    /// genuinely answer differently for a zoned-datetime DST overlap (the
    /// index keys instant plus zone, `=` keys the wall clock), which the
    /// measured acceptance suite pins.
    pub force_scan: bool,
}

impl NodePattern {
    /// Whether the node spells a label requirement or a property map: the
    /// shape that makes an element variable a *declaration* rather than a
    /// bare reference to an existing binding. The one predicate behind
    /// [`PathPattern::node_reuses_binding`].
    pub fn declares_shape(&self) -> bool {
        self.has_label_requirement() || self.properties.is_some()
    }

    /// Whether the node carries any label requirement at all — an
    /// expression, or a retained list — the label-only half of
    /// [`declares_shape`](Self::declares_shape) the seeded count's
    /// single-node eligibility reads.
    pub fn has_label_requirement(&self) -> bool {
        self.label_expr.is_some() || !self.labels.is_empty()
    }

    /// Whether the retained `labels` list alone can serve this node's
    /// label requirement by name: no expression (the list is the whole
    /// requirement — empty for an untyped node), or a static
    /// conjunction whose derived operand list is present. The one
    /// by-name/evaluate decision the executor's kernel gates and
    /// `node_ok`'s label arm read together: an expression the list
    /// cannot serve by name — dynamic, disjunctive, negated, or a
    /// stale empty pairing a producer left behind — keeps the
    /// expression evaluation, never a vacuous by-name match.
    pub fn labels_serve_by_name(&self) -> bool {
        match &self.label_expr {
            None => true,
            Some(_) => self.has_static_labels() && !self.labels.is_empty(),
        }
    }

    /// Whether the node constrains nothing the label/property half could
    /// check: [`Self::declares_shape`] is false and there is no inline
    /// `WHERE` — the whole node population. The one predicate behind the
    /// executor's whole-count arm and [`PathPattern::whole_population_node`].
    pub fn is_unconstrained(&self) -> bool {
        !self.declares_shape() && self.where_clause.is_none()
    }

    /// Whether the label requirement is static: no label expression, or
    /// a conjunction of plain labels — flat or grouped, the retained
    /// `labels` list being derived from the expression either way. The
    /// one canonical predicate the executor's seek, fold and
    /// shortest-path guards read; an anonymous node (no requirement)
    /// answers `true`.
    pub fn has_static_labels(&self) -> bool {
        self.label_expr
            .as_ref()
            .is_none_or(LabelExpr::is_static_conjunction)
    }

    /// The pattern's own static-conjunction operand names: the label
    /// expression's derivation
    /// ([`LabelExpr::static_conjunction_labels`], grouped and flat
    /// flattened alike) when the expression is a static conjunction,
    /// else the retained `labels` list's names (an expression-less
    /// pattern carries its requirement in the list alone); `None`
    /// declines — the expression names something a conjunction fold
    /// must not narrow it to. The one spelling of "the pattern's
    /// existing conjunction names" the planner's two label folds read.
    pub fn conjunction_names(&self) -> Option<Vec<SmallName>> {
        match &self.label_expr {
            None => Some(self.label_names().cloned().collect()),
            Some(expr) => expr.static_conjunction_labels(),
        }
    }

    /// The funnel's label-scan shape, classified once: a static
    /// conjunction the retained list serves by name, a disjunction
    /// fold the arms serve, or neither (the all-nodes tail). Exclusive
    /// by construction — a static conjunction never carries the `Or`
    /// the arms read — so the scan dispatches read one classification,
    /// never two re-asked accessors.
    pub fn label_scan(&self) -> LabelScanShape<'_> {
        if self.labels_serve_by_name() {
            LabelScanShape::Conjunction
        } else if let Some(arms) = self.static_disjunction_arms() {
            LabelScanShape::Disjunction(arms)
        } else {
            LabelScanShape::All
        }
    }

    /// The implicit anonymous boundary node of a synthesized quantified
    /// group — anonymous and unconstrained, exactly what `(()-[r:T]-()){m,n}`
    /// lowers for its `()`. The one spelling of the shape, at the type's
    /// home: the front's lowering and the executor's NFA compile and GPM
    /// anonymous start both build it.
    pub fn anonymous() -> Self {
        NodePattern {
            variable: None,
            labels: Vec::new(),
            label_expr: None,
            properties: None,
            prop_keys: Vec::new(),
            where_clause: None,
            force_scan: false,
        }
    }

    /// The label names, without their tokens.
    pub fn label_names(&self) -> impl Iterator<Item = &SmallName> {
        self.labels.iter().map(|(name, _)| name)
    }

    /// The disjunction arms of the pattern's label expression (LABS-1083)
    /// — the one accessor every consumer of the folded shape reads (the
    /// executor's union serve, the plan narration, the warning's scan
    /// shape), so the derivation is spelled once at the type's home.
    /// `None` for every other shape: no label expression, a plain
    /// conjunction, or a shape the classifier declines.
    pub fn static_disjunction_arms(&self) -> Option<DisjunctionArms<'_>> {
        self.label_expr.as_ref()?.static_disjunction_arms()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RelPattern {
    pub variable: Option<SmallName>,
    /// Static disjunction, retained for typed-CSR candidate selection, each
    /// name beside its token (`Unresolved` until planning resolves the
    /// pattern against a store, ADR-0541).
    pub types: Vec<NamedToken>,
    /// Complete CIP-14/CIP-156 relationship type expression.
    pub type_expr: Option<LabelExpr>,
    pub direction: Direction,
    pub properties: Option<Expr>,
    /// The literal keys of `properties`, each beside its token — see
    /// [`NodePattern::prop_keys`].
    pub prop_keys: Vec<NamedToken>,
    pub var_length: bool,
    pub min_hops: u32,
    pub max_hops: Option<u32>,
    pub where_clause: Option<Expr>,
    pub quantified: bool,
    /// The type list was written with the deprecated `|:` separator
    /// (`[:R|:T]`): the one fact the deprecation notification reads.
    pub legacy_type_separator: bool,
}

impl RelPattern {
    /// The type names, without their tokens.
    pub fn type_names(&self) -> impl Iterator<Item = &SmallName> {
        self.types.iter().map(|(name, _)| name)
    }

    /// Whether `type_expr` spells exactly the static `types` list — a
    /// single label, or an `Or` of the same labels in the same order
    /// (LABS-801). Such an expression is fully applied by any walk that
    /// filters on `types`, so per-edge admission need not re-evaluate it.
    /// Anything else — a negated or conjunctive expression, or a list the
    /// expression does not spell (the CREATE/MERGE rewrite sets `types`
    /// from a resolved type list beside an `And` expression, exactly that
    /// case) — answers `false` and keeps the per-edge evaluation.
    pub fn type_expr_is_static_types(&self) -> bool {
        match self.type_expr.as_ref() {
            Some(LabelExpr::Label(label)) => self.types.len() == 1 && label == &self.types[0].0,
            Some(LabelExpr::Or(items)) => {
                items.len() == self.types.len()
                    && items
                        .iter()
                        .zip(&self.types)
                        .all(|(item, ty)| matches!(item, LabelExpr::Label(label) if *label == ty.0))
            }
            _ => false,
        }
    }

    /// Whether this hop is exactly one fixed traversal: not
    /// variable-length, `min_hops == 1`, `max_hops` the same `Some(1)`
    /// — the quantifier invariant every plain-hop gate encodes, stated
    /// once at the type's home (the chain kernels' rel gate and the
    /// NFA's `plain_rel` read it).
    pub fn is_single_fixed_hop(&self) -> bool {
        !self.var_length && self.min_hops == 1 && self.max_hops == Some(1)
    }

    /// Whether the retained `types` list alone can admit this
    /// relationship's candidates: `type_expr` absent (an untyped hop —
    /// every type), or a single static label the one-entry list spells
    /// ([`type_expr_is_static_types`](Self::type_expr_is_static_types)
    /// over a one-type list — the single-type bound the degree
    /// estimator prices, and the only expression shape the kernel's
    /// adjacency serves, its `types` reads being a disjunction list).
    /// Every other expression — a disjunction, a conjunctive form
    /// (`[:A&B]`, the legacy `[:A:B]`, grouped or flat — a relationship
    /// has one type, so a conjunction matches nothing and no list
    /// spells it), a dynamic — answers `false` and keeps the walker's
    /// own `type_expr` evaluation.
    pub fn type_expr_is_single_static_type(&self) -> bool {
        self.type_expr.as_ref().is_none_or(|expr| {
            matches!(expr, LabelExpr::Label(_)) && self.type_expr_is_static_types()
        })
    }

    /// Whether the `types` list is the complete relationship-type filter:
    /// `type_expr` is absent (an untyped hop carries an empty list, which
    /// means "every type"), or it spells exactly the non-empty static
    /// list. An empty `Or` is a filter that matches nothing, not the
    /// any-type set, so it answers `false`.
    pub fn types_are_complete_filter(&self) -> bool {
        self.type_expr.is_none() || (self.type_expr_is_static_types() && !self.types.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

impl Direction {
    /// The opposite traversal direction (`Both` flips to itself).
    pub fn flip(self) -> Direction {
        match self {
            Direction::Outgoing => Direction::Incoming,
            Direction::Incoming => Direction::Outgoing,
            Direction::Both => Direction::Both,
        }
    }
}

#[cfg(test)]
mod tests {
    //! The pattern-model pins: the retained-list family
    //! (`types_are_complete_filter`, `type_expr_is_single_static_type`,
    //! `has_static_labels`) over the `rel`/node fixtures.

    use super::{Direction, LabelExpr, RelPattern, SmallName};

    fn label(name: &str) -> LabelExpr {
        LabelExpr::Label(SmallName::from_name(name))
    }

    fn rel(types: &[&str], type_expr: Option<LabelExpr>) -> RelPattern {
        RelPattern {
            variable: None,
            types: types
                .iter()
                .map(|name| relate_names::unresolved(SmallName::from_name(name)))
                .collect(),
            type_expr,
            direction: Direction::Outgoing,
            properties: None,
            prop_keys: Vec::new(),
            var_length: false,
            min_hops: 1,
            max_hops: Some(1),
            where_clause: None,
            quantified: false,
            legacy_type_separator: false,
        }
    }

    /// The `types` list is the complete filter for an absent expression
    /// (the untyped hop included) and for an expression spelling exactly
    /// the non-empty list; an empty `Or` (matches nothing), a negation, or
    /// a list the expression does not spell is not.
    #[test]
    fn types_are_the_complete_filter_only_when_the_list_says_all_of_it() {
        assert!(rel(&[], None).types_are_complete_filter());
        assert!(rel(&["A"], None).types_are_complete_filter());
        assert!(rel(&["A"], Some(label("A"))).types_are_complete_filter());
        assert!(rel(
            &["A", "B"],
            Some(LabelExpr::Or(vec![label("A"), label("B")]))
        )
        .types_are_complete_filter());
        assert!(!rel(&[], Some(LabelExpr::Or(Vec::new()))).types_are_complete_filter());
        assert!(
            !rel(&["A"], Some(LabelExpr::Not(Box::new(label("A"))))).types_are_complete_filter()
        );
        assert!(!rel(&["A"], Some(label("B"))).types_are_complete_filter());
        assert!(!rel(&[], Some(LabelExpr::Wildcard)).types_are_complete_filter());
    }

    /// `has_static_labels` is the derivation's criterion on the node:
    /// no expression answers true, the derivation's shapes answer true
    /// (the vocabulary table for the shapes lives in
    /// `label_expr`'s tests), everything else false.
    #[test]
    fn has_static_labels_is_the_nodes_derivation_criterion() {
        let mut np = super::NodePattern::anonymous();
        assert!(np.has_static_labels(), "no expression: no requirement");
        np.label_expr = Some(label("A"));
        assert!(np.has_static_labels());
        np.label_expr = Some(LabelExpr::And(vec![
            LabelExpr::And(vec![label("A"), label("B")]),
            label("C"),
        ]));
        assert!(np.has_static_labels(), "a grouped conjunction is static");
        np.label_expr = Some(LabelExpr::Or(vec![label("A"), label("B")]));
        assert!(!np.has_static_labels());
    }

    /// The single-type predicate's spec: the retained `types` list
    /// serves an absent expression (untyped — every type) and a single
    /// label the one-entry list spells, cross-checked against the list
    /// (`type_expr_is_static_types`); every other expression — a
    /// disjunction the kernel's disjunction-list reads do serve, but
    /// not this predicate; a conjunction, which no list spells; a
    /// negation; a wildcard; a label the list does not mirror — keeps
    /// the walker's own evaluation.
    #[test]
    fn the_types_list_serves_a_single_static_type_only() {
        assert!(rel(&[], None).type_expr_is_single_static_type());
        assert!(rel(&["A"], Some(label("A"))).type_expr_is_single_static_type());
        assert!(!rel(&[], Some(label("A"))).type_expr_is_single_static_type());
        assert!(!rel(&["A", "B"], Some(label("A"))).type_expr_is_single_static_type());
        assert!(!rel(&["A"], Some(label("B"))).type_expr_is_single_static_type());
        assert!(!rel(
            &["A", "B"],
            Some(LabelExpr::Or(vec![label("A"), label("B")]))
        )
        .type_expr_is_single_static_type());
        assert!(
            !rel(&["A"], Some(LabelExpr::And(vec![label("A"), label("B")])))
                .type_expr_is_single_static_type()
        );
        assert!(!rel(&["A"], Some(LabelExpr::Not(Box::new(label("A")))))
            .type_expr_is_single_static_type());
        assert!(!rel(&["A"], Some(LabelExpr::Wildcard)).type_expr_is_single_static_type());
    }
}
