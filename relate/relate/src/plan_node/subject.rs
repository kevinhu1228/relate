//! The MATCH subject (ADR-0344 phase 3): the operator's own object —
//! the pattern text shown in the `Details` column, and the cardinality
//! estimate ADR-0218 `PatternStats` can give it honestly.
//!
//! The pattern text is the static subject (variables, labels, rel types,
//! quantifier bounds); property and `WHERE` predicates are filters, not
//! the subject, so they stay out of the text (Neo4j renders them as
//! separate operators too). Label and type expressions beyond the
//! static conjunction/disjunction are not statically printable; the
//! retained static `labels`/`types` lists are what render.
//!
//! An index-backed start (ADR-0486) replaces the fused narration: the
//! operator becomes the seek's name (`NodeIndexSeek`,
//! `NodeIndexSeekByRange`) and the seek line leads the details — the
//! clause-granularity rename ADR-0344 phase 3 prescribes, never new
//! child nodes. The derivation lives in [`super::seek`].

use std::borrow::Cow;

use relate_ir::{BinaryOp, Direction, Expr, NodePattern, PathPattern, PatternElement, RelPattern};
use relate_names::SmallName;
use relate_planner::where_conjuncts_of;

use super::seek::IndexSeek;

/// The MATCH subject: the operator a pattern set lowers to and its
/// details text. A lone node with no relationships is a scan (it names
/// its labels, or scans all nodes when it has none); anything with a
/// relationship is an `Expand` over the rendered pattern texts. The
/// subject form names the operator; the `Optional(…)` wrap is derived
/// once here from that one fact — never re-spelled inside a form. An
/// index-backed start (ADR-0486, `seek`) replaces the fused narration:
/// the operator becomes the seek's name and the seek line leads the
/// details.
pub(super) fn match_subject(
    patterns: &[PathPattern],
    optional: bool,
    seek: Option<&IndexSeek>,
) -> (Cow<'static, str>, String) {
    let (operator, details) = if let Some(seek) = seek {
        seek_subject(seek, patterns)
    } else {
        fused_subject(patterns)
    };
    // The `Optional(…)` wrap, derived from the one operator fact —
    // whichever subject form named it.
    let operator = if optional {
        Cow::Owned(format!("Optional({operator})"))
    } else {
        operator
    };
    (operator, details)
}

/// The fused narration every unseekable MATCH keeps (ADR-0486's
/// fallbacks): a scan naming its labels, an `Expand` over the pattern
/// texts, the base operator the caller wraps. The every-node scan is
/// decided by the one where-blind derivation the naming and the
/// `AllNodesScan` warning share ([`is_all_nodes_scan`]) — the WHERE's
/// refinements belong to the warning and the seek narration, never
/// the fused operator.
fn fused_subject(patterns: &[PathPattern]) -> (Cow<'static, str>, String) {
    let operator = match lone_node_of(patterns) {
        Some(node) if is_all_nodes_scan(node) => "AllNodesScan",
        Some(_) => "NodeByLabelScan",
        None => "Expand",
    };
    (Cow::Borrowed(operator), pattern_texts(patterns))
}

/// The seek's replacement of the fused narration (ADR-0486): the
/// operator becomes the seek's name and the details lead with the seek
/// line. A multi-element pattern keeps its pattern text after the line
/// (the hops the fused operator still walks); a lone node's text the
/// line replaces.
fn seek_subject(seek: &IndexSeek, patterns: &[PathPattern]) -> (Cow<'static, str>, String) {
    let mut details = seek.line.clone();
    if lone_node_of(patterns).is_none() {
        details += ", ";
        details.push_str(&pattern_texts(patterns));
    }
    (Cow::Borrowed(seek.operator), details)
}

/// The classic label-less scan — no retained labels, no label
/// expression, whatever predicates filter it (ADR-0363's shape): the
/// half of [`is_all_nodes_scan`] the warning reads on its own, because
/// its WHERE-aware refinement must not touch the classic warning.
pub(super) fn is_label_less(node: &NodePattern) -> bool {
    node.labels.is_empty() && node.label_expr.is_none()
}

/// Whether a lone node pattern's scan answers every node — the one
/// where-blind derivation the operator naming reads (LABS-1083
/// review: the warning adds its WHERE-aware refinement on top, never
/// inside this fact). The classic label-less scan
/// ([`is_label_less`]); or the disjunction fold's bare `Or` over no
/// conjunction base with no map to key the per-arm lookups on — an
/// absent map, or a literal empty one (`MATCH (p {})` keys nothing; a
/// map that exists, a `$param` whole-map included, is never "no
/// map"). A WHERE conjunct equality refines this in the warning alone
/// ([`super::warning::match_warnings`] selects the disjunction
/// suggestion from it), never in the naming: the fused operator is the
/// where-blind approximation. Every other label shape — a conjunction,
/// a base-carrying fold, a wildcard, a negation — is
/// label-constrained, never every-node.
pub(super) fn is_all_nodes_scan(node: &NodePattern) -> bool {
    if is_label_less(node) {
        return true;
    }
    if !node.labels.is_empty() {
        return false;
    }
    match node.static_disjunction_arms() {
        Some(arms) => arms.base().is_empty() && map_keys_nothing(node),
        None => false,
    }
}

/// Whether the pattern's own map can key a per-arm lookup: no map at
/// all, or a literal empty one — a map that exists (a `$param`
/// whole-map included) always keys something or silently declines, and
/// is never the every-node shape's to claim.
pub(super) fn map_keys_nothing(node: &NodePattern) -> bool {
    match node.properties.as_ref() {
        None => true,
        Some(Expr::Map(pairs)) => pairs.is_empty(),
        Some(_) => false,
    }
}

/// The variables one clause's patterns introduce, through the IR's
/// canonical per-pattern enumerator (every variable a pattern binds —
/// node, relationship, and subpath — so a bound naming a relationship
/// of this clause is filtered too) — the one spelling of "the variables
/// that bind inside this clause" (the keyed-lookup narration's bound
/// filter and the disjunction scan warning's suggestion both read it: a
/// bound referencing one of them cannot be keyed at the start element,
/// LABS-328).
pub(super) fn clause_node_variables(patterns: &[PathPattern]) -> Vec<SmallName> {
    patterns
        .iter()
        .flat_map(relate_ir::pattern_anchor_variables)
        .collect()
}

/// The node pattern's equality-filtered property keys, kept as the two
/// shapes the executor gates differently (LABS-1083): the pattern's own
/// map keys (the fold's anchored equalities — the funnel serves the
/// whole map per arm, so the narration requires every map key served on
/// every arm) and the WHERE clause's `var.key = …` conjunct keys (each
/// conjunct becomes its own `Seek` — one served key suffices). A key
/// whose bound reads a variable the clause's own patterns introduce is
/// skipped either way: the funnel cannot evaluate it when it keys the
/// start element (the variable binds only inside this clause's walk,
/// and the funnel's own `range_seek_expr` declines exactly these
/// bounds, LABS-328) — the plan never claims a seek the funnel would
/// decline (ADR-0486). The one recognition both keyed-seek consumers
/// read: the narration's index-pair check and the scan warning's
/// suggestion.
pub(super) fn keyed_equalities(
    node: &NodePattern,
    where_clause: Option<&Expr>,
    pattern_vars: &[SmallName],
) -> KeyedEqualities {
    let mut map_keys = Vec::new();
    if let Some(Expr::Map(pairs)) = node.properties.as_ref() {
        map_keys.extend(
            pairs
                .iter()
                .filter(|(_, value)| !bound_reads_pattern_var(value, pattern_vars))
                .map(|(key, _)| key.clone()),
        );
    }
    let mut conjunct_keys = Vec::new();
    if let Some(var) = node.variable.as_ref() {
        for conjunct in where_conjuncts_of(where_clause) {
            let Expr::Binary {
                op: BinaryOp::Eq,
                left,
                right,
            } = conjunct
            else {
                continue;
            };
            if let Some(((conjunct_var, key), bound)) =
                relate_ir::orient_side(relate_ir::var_prop, left, right)
            {
                if conjunct_var == var && !bound_reads_pattern_var(bound, pattern_vars) {
                    conjunct_keys.push(key.to_string());
                }
            }
        }
    }
    KeyedEqualities {
        map_keys,
        conjunct_keys,
    }
}

/// The two keyed-equality key shapes [`keyed_equalities`] answers —
/// never one flattened list, because the executor gates them
/// differently (the map serves per arm as a unit; each WHERE conjunct
/// is its own `Seek`).
pub(super) struct KeyedEqualities {
    /// The pattern map's keys — every one must be index-served on every
    /// arm before the narration claims the map's seek.
    pub(super) map_keys: Vec<String>,
    /// The WHERE conjuncts' keys — any one served key narrates.
    pub(super) conjunct_keys: Vec<String>,
}

/// Whether a keyed-seek candidate is a point/membership lookup (`=`, `IN`,
/// narrating `NodeByLabelSeek`) or a range comparison (`<`, `<=`, `>`, `>=`,
/// narrating `NodeIndexSeekByRange`).
pub(super) enum KeyedSeekKind {
    Point,
    Range,
}

/// One keyed-seek candidate in priority order: every key in `keys` must be
/// served by a RANGE index on every label arm (a multi-key unit for the
/// pattern's property map; a single key for each WHERE conjunct), with
/// `keys[0]` narrated in the details line.
pub(super) struct KeyedSeekCandidate {
    pub(super) keys: Vec<String>,
    pub(super) kind: KeyedSeekKind,
}

/// Ordered keyed-seek candidates for `keyed_label_seek`: pattern-map
/// equalities (as one all-or-nothing unit), then WHERE equality conjuncts,
/// then WHERE `IN` conjuncts, then non-constant WHERE comparison conjuncts
/// (`<`, `<=`, `>`, `>=`). Bounds that read any variable introduced by the
/// clause's own patterns are skipped, matching the runtime funnel's
/// readiness gate.
pub(super) fn keyed_seek_candidates(
    node: &NodePattern,
    where_clause: Option<&Expr>,
    pattern_vars: &[SmallName],
) -> Vec<KeyedSeekCandidate> {
    let eq = keyed_equalities(node, where_clause, pattern_vars);
    let mut out = Vec::new();
    if !eq.map_keys.is_empty() {
        out.push(KeyedSeekCandidate {
            keys: eq.map_keys,
            kind: KeyedSeekKind::Point,
        });
    }
    for key in eq.conjunct_keys {
        out.push(KeyedSeekCandidate {
            keys: vec![key],
            kind: KeyedSeekKind::Point,
        });
    }
    let Some(var) = node.variable.as_ref() else {
        return out;
    };
    let mut cmp_keys = Vec::new();
    for conjunct in where_conjuncts_of(where_clause) {
        let Expr::Binary { op, left, right } = conjunct else {
            continue;
        };
        if !matches!(
            op,
            BinaryOp::In | BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte
        ) {
            continue;
        }
        let Some((key, bound, oriented_op)) =
            relate_ir::orient(|e| relate_ir::key_of(e, var), left, right, *op)
        else {
            continue;
        };
        if bound_reads_pattern_var(bound, pattern_vars) {
            continue;
        }
        match oriented_op {
            BinaryOp::In => out.push(KeyedSeekCandidate {
                keys: vec![key.to_string()],
                kind: KeyedSeekKind::Point,
            }),
            // Statically-priceable bounds (literals and parameters) are
            // already evaluated — and possibly crossover-declined
            // (ADR-0493) — by `counted_seek`; do not re-admit them here
            // as an unpriced range seek.
            BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte
                if !bound.is_seek_const() && !matches!(bound, Expr::RuntimeValue(_)) =>
            {
                cmp_keys.push(key.to_string());
            }
            _ => {}
        }
    }
    for key in cmp_keys {
        out.push(KeyedSeekCandidate {
            keys: vec![key],
            kind: KeyedSeekKind::Range,
        });
    }
    out
}

/// Whether an equality's bound side reads a variable the clause's own
/// patterns introduce — a bound the keyed lookup cannot evaluate at the
/// start element, however the funnel spells the decline.
fn bound_reads_pattern_var(bound: &Expr, pattern_vars: &[SmallName]) -> bool {
    let mut vars = std::collections::HashSet::new();
    relate_ir::expr_vars(bound, &mut vars);
    pattern_vars
        .iter()
        .any(|v| v.with_str(|name| vars.contains(name)))
}

/// A pattern set's lone node, when the set is a single pattern that is a
/// single node with no relationships — the scan shape. The one MATCH-shape
/// decomposition every read of the shape shares (the operator naming, the
/// estimate, the scan warning), never a second `[single]` + `lone_node`
/// spelling at a caller.
pub(super) fn lone_node_of(patterns: &[PathPattern]) -> Option<&NodePattern> {
    let [single] = patterns else {
        return None;
    };
    lone_node(single)
}

/// The node's one static scan label, when it has exactly one retained
/// label and a label expression that either is a static conjunction or
/// carries the disjunction fold's `Or` beside it (`And([C, Or([A, B])])`
/// after the fold: the `:C` population is still the scan, LABS-1083) —
/// the only shape a single `(label, property)` index serves, and the
/// one derivation the estimate and the `MissingIndex` notification
/// share. A bare `Or` over no base answers none: its scan is the whole
/// store.
pub(super) fn single_static_label(node: &NodePattern) -> Option<&SmallName> {
    let [(label, _)] = node.labels.as_slice() else {
        return None;
    };
    match node.label_expr.as_ref() {
        None => Some(label),
        Some(expr) => {
            if expr.is_static_conjunction() {
                return Some(label);
            }
            // The fold's base-carrying shape: the `Or` rides beside the
            // retained conjunction, which stays the scan's population.
            node.static_disjunction_arms()
                .is_some_and(|arms| !arms.base().is_empty())
                .then_some(label)
        }
    }
}

/// Every pattern's text, statement order, comma-joined — the subject of a
/// multi-pattern MATCH or a CREATE.
pub(super) fn pattern_texts(patterns: &[PathPattern]) -> String {
    patterns
        .iter()
        .map(pattern_text)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A pattern's lone node, when the pattern is a single node with no
/// relationships — the scan shape.
pub(super) fn lone_node(pattern: &PathPattern) -> Option<&NodePattern> {
    if pattern.rels.is_empty() && pattern.nodes.len() == 1 {
        Some(&pattern.nodes[0])
    } else {
        None
    }
}

/// One hop's text: `(start)-[:R]->(end)` — the fused breakdown's per-hop
/// subject (virtual plan operators), the same compact spelling the
/// pattern text renders for the hop's slice.
pub(super) fn hop_text(pattern: &PathPattern, hop: usize) -> String {
    let mut text = String::new();
    push_node(&mut text, &pattern.nodes[hop]);
    let rel = &pattern.rels[hop];
    push_plain_rel(&mut text, rel);
    push_node(&mut text, &pattern.nodes[hop + 1]);
    text
}

/// One pattern as text: the named-path prefix, then the elements (the
/// lossless form) or the compact node/rel interleave.
pub(super) fn pattern_text(pattern: &PathPattern) -> String {
    let mut text = String::new();
    if let Some(variable) = &pattern.variable {
        push_name(&mut text, variable);
        text.push_str(" = ");
    }
    if !pattern.elements.is_empty() {
        for element in &pattern.elements {
            push_element(&mut text, element);
        }
    } else {
        for (index, node) in pattern.nodes.iter().enumerate() {
            push_node(&mut text, node);
            if let Some(rel) = pattern.rels.get(index) {
                push_plain_rel(&mut text, rel);
            }
        }
    }
    text
}

/// Append one pattern element — a node, a directed relationship, or a
/// quantified group with its hop bounds. A quantified element that IS a
/// var-length relationship (every `-[r:T*m..n]-` spelling lowers to it,
/// LABS-661) renders in the compact spelling: the plan text is the same
/// for every spelling of the pattern, one engine.
fn push_element(text: &mut String, element: &PatternElement) {
    match element {
        PatternElement::Node(node) => push_node(text, node),
        PatternElement::Relationship(rel) => push_plain_rel(text, rel),
        PatternElement::Quantified(quantified) => {
            if let Some(rel) = quantified.implicit_var_length_rel() {
                push_rel(text, rel, Some((quantified.min, quantified.max)));
                return;
            }
            text.push('(');
            for element in &quantified.elements {
                push_element(text, element);
            }
            text.push(')');
            push_quantifier(text, quantified.min, quantified.max);
        }
    }
}

/// Push one name's text (the narration renders names through their text
/// arms — byte-identical to the query's spelling).
fn push_name(text: &mut String, name: &SmallName) {
    name.with_str(|name_text| text.push_str(name_text));
}

/// Append one node: `(variable:Label1:Label2)`.
fn push_node(text: &mut String, node: &NodePattern) {
    text.push('(');
    if let Some(variable) = &node.variable {
        push_name(text, variable);
    }
    for label in node.label_names() {
        text.push(':');
        push_name(text, label);
    }
    text.push(')');
}

/// Append a relationship in its own spelling: a var-length or quantified
/// relationship renders its own hop bounds. The one place that reads
/// them, so the pattern text and the fused breakdown's per-hop subject
/// cannot spell a hop differently.
fn push_plain_rel(text: &mut String, rel: &RelPattern) {
    push_rel(
        text,
        rel,
        (rel.var_length || rel.quantified).then_some((rel.min_hops, rel.max_hops)),
    );
}

/// Append one relationship with its direction: `-[v:T1|T2*1..2]->`. The
/// quantifier bounds are the caller's — the rel's own for a plain
/// var-length element, the quantifier's for a quantified element rendered
/// in the compact spelling.
fn push_rel(text: &mut String, rel: &RelPattern, quantifier: Option<(u32, Option<u32>)>) {
    if rel.direction == Direction::Incoming {
        text.push_str("<-");
    } else {
        text.push('-');
    }
    text.push('[');
    if let Some(variable) = &rel.variable {
        push_name(text, variable);
    }
    for (index, rel_type) in rel.type_names().enumerate() {
        if index > 0 {
            text.push('|');
        }
        text.push(':');
        push_name(text, rel_type);
    }
    if let Some((min, max)) = quantifier {
        push_quantifier(text, min, max);
    }
    text.push(']');
    if rel.direction == Direction::Outgoing {
        text.push_str("->");
    } else {
        text.push('-');
    }
}

/// Append a hop-bounds quantifier: `*n` for a bounded exact count, else
/// `*min..max` (`max` empty when the bound is open).
fn push_quantifier(text: &mut String, min: u32, max: Option<u32>) {
    text.push('*');
    match max {
        Some(max) if max == min => text.push_str(&min.to_string()),
        Some(max) => {
            text.push_str(&min.to_string());
            text.push_str("..");
            text.push_str(&max.to_string());
        }
        None => {
            text.push_str(&min.to_string());
            text.push_str("..");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::fixtures::{compact, comparison, node, rel, seeking};
    use super::super::seek::index_seek;
    use super::*;

    #[test]
    fn scan_subjects_name_their_labels() {
        let labeled = compact(vec![node(Some("n"), &["Person"])], Vec::new());
        assert_eq!(
            match_subject(std::slice::from_ref(&labeled), false, None),
            ("NodeByLabelScan".into(), "(n:Person)".to_string())
        );
        let bare = compact(vec![node(None, &[])], Vec::new());
        assert_eq!(
            match_subject(&[bare], false, None),
            ("AllNodesScan".into(), "()".to_string())
        );
    }

    #[test]
    fn expand_subjects_carry_the_pattern_text_with_bounds() {
        let quantified = compact(
            vec![node(None, &["Person"]), node(None, &["Person"])],
            vec![rel(&["KNOWS"], 1, Some(2))],
        );
        assert_eq!(
            match_subject(std::slice::from_ref(&quantified), false, None),
            (
                "Expand".into(),
                "(:Person)-[:KNOWS*1..2]->(:Person)".to_string()
            )
        );
        let fixed = compact(
            vec![node(Some("a"), &[]), node(Some("b"), &[])],
            vec![rel(&["KNOWS"], 1, None)],
        );
        assert_eq!(
            match_subject(&[fixed], false, None),
            ("Expand".into(), "(a)-[:KNOWS]->(b)".to_string())
        );
        // An open-bounded var-length: `*1..`.
        let mut open = rel(&["KNOWS"], 1, None);
        open.var_length = true;
        let open = compact(vec![node(Some("a"), &[]), node(Some("b"), &[])], vec![open]);
        assert_eq!(
            match_subject(&[open], false, None),
            ("Expand".into(), "(a)-[:KNOWS*1..]->(b)".to_string())
        );
    }

    #[test]
    fn optional_matches_wrap_their_operator_prefix() {
        let bare = compact(vec![node(None, &[])], Vec::new());
        assert_eq!(
            match_subject(&[bare], true, None),
            ("Optional(AllNodesScan)".into(), "()".to_string())
        );
        let labeled = compact(vec![node(Some("n"), &["Person"])], Vec::new());
        assert_eq!(
            match_subject(&[labeled], true, None),
            ("Optional(NodeByLabelScan)".into(), "(n:Person)".to_string())
        );
        let expand = compact(
            vec![node(Some("a"), &[]), node(Some("b"), &[])],
            vec![rel(&["KNOWS"], 1, None)],
        );
        assert_eq!(
            match_subject(&[expand], true, None),
            ("Optional(Expand)".into(), "(a)-[:KNOWS]->(b)".to_string())
        );
    }

    #[test]
    fn multi_pattern_matches_join_their_texts() {
        let first = compact(vec![node(Some("a"), &["A"])], Vec::new());
        let second = compact(vec![node(Some("b"), &["B"])], Vec::new());
        assert_eq!(
            match_subject(&[first, second], false, None),
            ("Expand".into(), "(a:A), (b:B)".to_string())
        );
    }

    #[test]
    fn named_paths_and_quantified_groups_render() {
        let mut named = compact(
            vec![node(Some("a"), &[]), node(Some("b"), &[])],
            vec![rel(&["R"], 1, None)],
        );
        named.variable = Some(SmallName::from_name("p"));
        assert_eq!(pattern_text(&named), "p = (a)-[:R]->(b)");
        let mut group = compact(
            vec![node(None, &[]), node(None, &[])],
            vec![rel(&["R"], 1, None)],
        );
        group.elements = vec![
            PatternElement::Node(node(None, &[])),
            PatternElement::Relationship(rel(&["R"], 1, None)),
            PatternElement::Node(node(None, &[])),
        ];
        assert_eq!(pattern_text(&group), "()-[:R]->()");
        // A quantified group renders its bounds: `((a)-[:R]->(b))*1..2`.
        let quantified = PathPattern {
            variable: None,
            subpath_variable: None,
            length_variable: None,
            elements: vec![PatternElement::Quantified(
                relate_ir::QuantifiedPathPattern {
                    subpath_variable: None,
                    elements: vec![
                        PatternElement::Node(node(Some("a"), &[])),
                        PatternElement::Relationship(rel(&["R"], 1, None)),
                        PatternElement::Node(node(Some("b"), &[])),
                    ],
                    where_clause: None,
                    min: 1,
                    max: Some(2),
                },
            )],
            nodes: Vec::new(),
            rels: Vec::new(),
            where_clause: None,
            mode: None,
            selector: None,
            is_shortest_path_function: false,
        };
        assert_eq!(pattern_text(&quantified), "((a)-[:R]->(b))*1..2");
    }

    /// LABS-661: a quantified element that IS a var-length relationship
    /// (implicit boundary nodes — what every `-[r:T*m..n]-` spelling
    /// lowers to) renders in the compact spelling, so the plan text is
    /// identical for every spelling of the pattern.
    #[test]
    fn quantified_var_length_renders_in_the_compact_spelling() {
        let quantified = PathPattern {
            variable: Some(SmallName::from_name("p")),
            subpath_variable: None,
            length_variable: None,
            elements: vec![
                PatternElement::Node(node(Some("a"), &["A"])),
                PatternElement::Quantified(relate_ir::QuantifiedPathPattern {
                    subpath_variable: None,
                    elements: vec![
                        PatternElement::Node(node(None, &[])),
                        // The plain one-hop inner rel (`var_length` false):
                        // the hop bounds live on the quantifier.
                        PatternElement::Relationship(rel(&["R"], 1, None)),
                        PatternElement::Node(node(None, &[])),
                    ],
                    where_clause: None,
                    min: 1,
                    max: Some(2),
                }),
                PatternElement::Node(node(None, &["B"])),
            ],
            nodes: Vec::new(),
            rels: Vec::new(),
            where_clause: None,
            mode: None,
            selector: None,
            is_shortest_path_function: false,
        };
        assert_eq!(pattern_text(&quantified), "p = (a:A)-[:R*1..2]->(:B)");
    }

    /// A multi-element pattern keeps its pattern text after the seek
    /// line (ADR-0486) — the hops the fused operator still walks — and
    /// the estimate is the seek's own count, where the fused `Expand`
    /// offered none.
    #[test]
    fn a_multi_element_pattern_keeps_its_text_after_the_seek_line() {
        let stats = seeking(&[("User", 10)], &[], &[("User", "age", 5)], BTreeMap::new());
        let patterns = [compact(
            vec![node(Some("n"), &["User"]), node(Some("m"), &["User"])],
            vec![rel(&["LINKS"], 1, None)],
        )];
        let where_age = comparison("n", "age", relate_ir::BinaryOp::Gt, relate_ir::Expr::Int(5));
        let seek = index_seek(&patterns, Some(&where_age), &stats)
            .expect("the start element's window serves");
        assert_eq!(
            match_subject(&patterns, false, Some(&seek)),
            (
                "NodeIndexSeekByRange".into(),
                "RANGE INDEX n:User(age) WHERE age > 5, (n:User)-[:LINKS]->(m:User)".to_string()
            )
        );
        assert_eq!(seek.rows, Some(5), "the seek's own count");
        // An OPTIONAL MATCH wraps the seek's name the fused form's way.
        assert_eq!(
            match_subject(&patterns, true, Some(&seek)).0,
            "Optional(NodeIndexSeekByRange)"
        );
    }
}
