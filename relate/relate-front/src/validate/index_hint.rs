//! `USING INDEX` hint fulfillability: 42N62 for an undefined hint variable,
//! 42N76 for a hint the MATCH cannot serve.
//!
//! A hint `USING INDEX <var>:<Label>(<prop>)` is fulfillable exactly when
//! the MATCH's graph pattern binds `<var>` as a *node* carrying `<Label>`
//! (in the pattern or a label predicate) or as a *relationship* of type
//! `<Label>` (in the pattern's type expression), and the WHERE clause
//! contains a compatible predicate on `<var>.<prop>` — an
//! equality/range comparison, an `IN`, a string predicate, `IS NOT NULL`
//! (served from a RANGE index, so not under a `TEXT INDEX` hint), or a
//! `point.withinBBox(<var>.<prop>, …)` bounding box (the point seek, a
//! plain `USING INDEX` hint only). The predicate must sit in the WHERE
//! clause's top-level boolean structure — reachable through `AND`, `OR`,
//! `NOT` and parentheses only; under `XOR` or any other expression it does
//! not count (live Neo4j 2026.11). `id(v)`/`elementId(v)` as the
//! compared value is not a constant an index can serve, and `IS NULL`,
//! `NOT v.p IS NULL` and `<>` are not index predicates either (all
//! live-verified, 2026.10.1). Every rule here is live-verified against
//! neo4j:2026.09-enterprise; Relate's planner is not cost-based, so the
//! hint steers nothing — only the compile-time rejection is reproduced.
//!
//! The typed spellings — `USING RANGE INDEX <var>:<Label>(<prop>)`
//! (`relate_parser::IndexHintKind::RangeIndex`) and `USING TEXT INDEX
//! <var>:<Label>(<prop>)` (`relate_parser::IndexHintKind::TextIndex`) —
//! pass through this same battery: RANGE was verified against Neo4j
//! 2026.10.1 accepted-with-an-equality-predicate and TEXT with a CONTAINS
//! predicate. The kind-specific rules are `IS NOT NULL`
//! (`IndexHintKind::serves_is_not_null`: plain and RANGE hints are served
//! by it, a TEXT hint is not) and the point bounding box
//! (`IndexHintKind::serves_point_seek`: the plain hint only), and the
//! compared value (`IndexHintKind::serves_only_strings`: a TEXT hint is not
//! served by a comparison or `IN` whose value is known not to be a string,
//! such as `n.age = 30` or `n.name IN ['a', null]` — live Neo4j 2026.11).
//! Otherwise the kinds differ only in the spelling the 42N76 text renders.
//!
//! Label and property identity is exact (labels are case-sensitive
//! everywhere else in the engine; only function names are matched
//! case-insensitively).

use crate::ast::tree::keeps_operand_predicates;
use crate::ident_hash::IdentHashMap;
use relate_model::identifier::quote_identifier_shaped;
use relate_names::SmallName;

use relate_core::LiteralValueKind;
use relate_error::{EngineError, ErrorKind};
use relate_parser::{Clause, Expr, IndexHint, LabelExpr, MatchClause, PatternElement};

use super::static_literal::{outside, static_list_element_kinds, static_type_outside};

/// The hint battery, one pass per `MATCH` clause.
pub fn validate_index_hints(clauses: &[Clause]) -> Result<(), EngineError> {
    for clause in clauses {
        if let Clause::Match(mc) = clause {
            reject_unfulfillable_index_hints(mc)?;
        }
    }
    Ok(())
}

fn reject_unfulfillable_index_hints(mc: &MatchClause) -> Result<(), EngineError> {
    if mc.using_index.is_empty() {
        return Ok(());
    }
    let pattern = PatternBindings::of(&mc.pattern);
    for hint in &mc.using_index {
        let Some(binding) = pattern.get(&hint.variable) else {
            return Err(hint.variable.with_str(EngineError::undefined_variable));
        };
        // A node hint needs its label asserted by the pattern or a WHERE
        // label predicate; a relationship hint (`USING INDEX r:REL(p)`)
        // needs the type in the relationship pattern's type expression.
        let labelled = match binding {
            Binding::Node(labels) => {
                labels.contains(&hint.label)
                    || where_has_label(mc.where_expr.as_ref(), &hint.variable, &hint.label)
            }
            Binding::Relationship(types) => types.contains(&hint.label),
        };
        if !(labelled && where_has_index_predicate(mc.where_expr.as_ref(), hint)) {
            return Err(unfulfillable_hint(hint));
        }
    }
    Ok(())
}

fn unfulfillable_hint(hint: &IndexHint) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidPatternCharacter,
        format!(
            "unfulfillable hints: the hint(s) USING {} {}:{}({}) cannot be fulfilled",
            hint.kind.as_written(),
            // Both names render through the canonical display quoting
            // (bare when plain, backtick-escaped otherwise — the same
            // policy `properties_text` applies), so an exotic name
            // cannot break the message carrying it.
            hint.variable.with_str(quote_identifier_shaped),
            hint.label.with_str(quote_identifier_shaped),
            hint.properties_text()
        ),
    )
}

/// How one pattern variable is bound, with the labels or types its
/// pattern asserts.
enum Binding<'a> {
    Node(&'a [SmallName]),
    Relationship(&'a [SmallName]),
}

/// The graph pattern's variable bindings: the labels asserted per node
/// variable and the types asserted per relationship variable. A name bound
/// as a node anywhere in the graph pattern is a node binding; only
/// relationship-only names are relationships (the type-conflict rule
/// reports the mixed case; the hint only needs the label set).
#[derive(Default)]
struct PatternBindings {
    nodes: IdentHashMap<SmallName, Vec<SmallName>>,
    relationships: IdentHashMap<SmallName, Vec<SmallName>>,
}

impl PatternBindings {
    fn of(patterns: &[relate_parser::PatternPath]) -> Self {
        let mut bindings = Self::default();
        for path in patterns {
            for element in &path.elements {
                bindings.bind(element);
            }
        }
        bindings
    }

    /// Bind one pattern element's variables, recursing into a quantified
    /// group (the one element walk both the flat and the nested view use).
    fn bind(&mut self, element: &PatternElement) {
        match element {
            PatternElement::Node(node) => {
                if let Some(name) = &node.variable {
                    let labels = self.nodes.entry(name.clone()).or_default();
                    if let Some(label_expr) = &node.label_expr {
                        collect_asserted_labels(label_expr, labels);
                    }
                }
            }
            PatternElement::Relationship(rel) => {
                if let Some(name) = &rel.variable {
                    let types = self.relationships.entry(name.clone()).or_default();
                    if let Some(type_expr) = &rel.type_expr {
                        collect_asserted_labels(type_expr, types);
                    }
                }
            }
            PatternElement::Quantified(qpp) => {
                for inner in &qpp.elements {
                    self.bind(inner);
                }
            }
        }
    }

    /// The binding of `name`; a node binding wins over a relationship one.
    fn get(&self, name: &SmallName) -> Option<Binding<'_>> {
        self.nodes
            .get(name)
            .map(|labels| Binding::Node(labels))
            .or_else(|| {
                self.relationships
                    .get(name)
                    .map(|types| Binding::Relationship(types))
            })
    }
}

/// The label names a label expression *asserts*: a conjunction asserts each
/// conjunct, a disjunction asserts none of them (any one may hold), and a
/// negated or dynamic label asserts nothing usable for a hint.
fn collect_asserted_labels(expr: &LabelExpr, out: &mut Vec<SmallName>) {
    match expr {
        LabelExpr::Label(name) => {
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        LabelExpr::And(parts) => {
            for part in parts {
                collect_asserted_labels(part, out);
            }
        }
        LabelExpr::Or(_) | LabelExpr::Not(_) | LabelExpr::Wildcard | LabelExpr::Dynamic(_) => {}
    }
}

/// Whether the WHERE clause asserts `<var>:<label>` (Neo4j accepts a hint
/// whose label is supplied by a label predicate rather than the pattern).
fn where_has_label(expr: Option<&Expr>, variable: &SmallName, label: &SmallName) -> bool {
    let Some(expr) = expr else { return false };
    crate::ast::tree::expr_contains(
        expr,
        |_, _| true,
        |node| match node {
            Expr::HasLabel(has_label) => {
                if has_label.negated
                    || !matches!(&has_label.expr, Expr::Variable(name) if name == variable)
                {
                    return false;
                }
                let mut labels = Vec::new();
                collect_asserted_labels(&has_label.label_expr, &mut labels);
                labels.iter().any(|asserted| asserted == label)
            }
            _ => false,
        },
        crate::ast::tree::SubqueryDescent::Opaque,
    )
}

/// Whether the WHERE clause contains a compatible index predicate on the
/// hint's `<variable>.<property>`.
fn where_has_index_predicate(expr: Option<&Expr>, hint: &IndexHint) -> bool {
    let Some(expr) = expr else { return false };
    let target = |e: &Expr| match e {
        Expr::Property(prop) => match &prop.expr {
            Expr::Variable(name) if name == &hint.variable => {
                hint.properties.contains(&prop.property)
            }
            _ => false,
        },
        _ => false,
    };
    let usable_value = |e: &Expr| {
        !(hint.kind.serves_only_strings() && is_known_non_string(e))
            && match e {
                Expr::FunctionCall(fc) => {
                    let name = fc.name.with_str(str::to_ascii_lowercase);
                    name != "id" && name != "elementid"
                }
                _ => true,
            }
    };
    // Only the top-level boolean structure is searched (see
    // `descends_to_servable_operand`); subquery bodies stay opaque: an
    // index predicate lives in this clause's own WHERE.
    crate::ast::tree::expr_contains(
        expr,
        |parent, _| descends_to_servable_operand(parent),
        |node| match node {
            Expr::Comparison(cmp) => {
                let op = cmp.op;
                matches!(op, "=" | "<" | ">" | "<=" | ">=")
                    && ((target(&cmp.left) && usable_value(&cmp.right))
                        || (target(&cmp.right) && usable_value(&cmp.left)))
            }
            Expr::In(in_expr) => {
                target(&in_expr.expr)
                    && !(hint.kind.serves_only_strings()
                        && list_holds_known_non_string(&in_expr.list))
            }
            Expr::StringMatch(m) => target(&m.left),
            // A RANGE index serves `IS NOT NULL` (live 2026.10.1); a TEXT
            // index hint does not, and `IS NULL` / `NOT x IS NULL` stay
            // unfulfillable under every kind.
            Expr::IsNull(n) => n.negated && hint.kind.serves_is_not_null() && target(&n.expr),
            // A bounding-box predicate over the hinted property is the
            // point index's seek; its corners may be any expression.
            Expr::FunctionCall(fc) => {
                hint.kind.serves_point_seek()
                    && fc.name.with_str(str::to_ascii_lowercase) == "point.withinbbox"
                    && fc.args.first().is_some_and(target)
            }
            _ => false,
        },
        crate::ast::tree::SubqueryDescent::Opaque,
    )
}

/// Whether the hint search descends from `parent` into its operands: the
/// WHERE clause's boolean structure — `AND`, `OR`, `NOT` and parentheses —
/// carries a servable predicate in its operands, while every other
/// expression is a leaf. An exclusive `XOR` hides its operands (Neo4j
/// rejects a hint whose property occurs only under `XOR`), and so does any
/// non-boolean wrapper (a `CASE`, a comprehension, a comparison of a
/// predicate).
fn descends_to_servable_operand(parent: &Expr) -> bool {
    let op = match parent {
        Expr::Paren(_) => return true,
        Expr::Binary(binary) => binary.op,
        Expr::Unary(unary) => unary.op,
        _ => return false,
    };
    keeps_operand_predicates(op)
}

/// Whether `value` is statically known not to be a STRING: its static type
/// (a literal, or the plan-cache placeholder standing for one, ADR-0503) is
/// decided and is not `STRING`. A value of undecided type (a caller's
/// parameter, a variable, a property, a function result) may be a string at
/// run time, so a TEXT index hint over it stays fulfillable.
fn is_known_non_string(value: &Expr) -> bool {
    static_type_outside(value, &[LiteralValueKind::String]).is_some()
}

/// Whether an `IN` list holds an element statically known not to be a
/// STRING — a list literal or the plan-cache placeholder standing for one,
/// read through the shared list-element derivation; any other list spelling
/// is undecided.
fn list_holds_known_non_string(list: &Expr) -> bool {
    static_list_element_kinds(list).is_some_and(|kinds| {
        kinds
            .into_iter()
            .any(|kind| outside(kind, &[LiteralValueKind::String]).is_some())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate(query: &str) -> Result<(), String> {
        crate::validate::parse_and_validate(query, validate_index_hints)
    }

    /// 42N62: an index hint must name a variable the pattern binds (live
    /// Neo4j 2026.09).
    #[test]
    fn an_undefined_hint_variable_is_42n62() {
        let query =
            "MATCH (n:Person)-->() USING INDEX m:Person(name) WHERE n.name = 'kabam' RETURN n";
        let err = validate(query).unwrap_err();
        assert!(err.contains("not defined"), "{query}: {err}");
    }

    /// 42N76: an index hint must be fulfillable by the pattern's label and
    /// the WHERE predicate (all live Neo4j 2026.09).
    #[test]
    fn unfulfillable_index_hints_are_rejected() {
        for query in [
            // The pattern's node carries no hinted label.
            "MATCH (n) USING INDEX n:Person(name) WHERE n.name = 'Johan' RETURN n",
            "MATCH (n) USING INDEX n:N(prop) WHERE n:B AND n.prop = 'hello' RETURN n",
            // The label matches only case-insensitively.
            "MATCH (n:Person) USING INDEX n:person(name) WHERE n.name = 'Johan' RETURN n",
            // The predicate uses a different property.
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.lastname = 'Teleman' RETURN n",
            // The hinted variable is a relationship.
            "MATCH ()-[n]-() USING INDEX n:Person(name) WHERE n.name = 'Johan' RETURN n",
            // `id()`/`elementId()` is not an index-usable value.
            "MATCH (n:Person) USING INDEX n:Person(id) WHERE n.id = id(n) RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(id) WHERE n.id = elementId(n) RETURN n",
            // A RANGE or TEXT hint is not a point seek: a bounding box does
            // not fulfil it (one row per kind).
            "MATCH (p:Label) USING RANGE INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            "MATCH (p:Label) USING TEXT INDEX p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            // A relationship hint whose pattern carries another type.
            "MATCH ()-[r:OTHER]->() USING INDEX r:REL(age) WHERE r.age > 1 RETURN r",
            // No compatible predicate at all.
            "MATCH (n:Person) USING INDEX n:Person(age) RETURN n",
            // `IS NULL` is not index-servable; live rejects the `NOT … IS NULL`
            // spelling too (the same meaning as `IS NOT NULL`, still 42N76).
            "MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NULL RETURN n",
            "MATCH (n:User) USING INDEX n:User(email) WHERE NOT n.email IS NULL RETURN n",
            // A TEXT index hint is not served by `IS NOT NULL` (live).
            "MATCH (n:User) USING TEXT INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            // A disjunctive label predicate asserts no single label.
            "MATCH (n) USING INDEX n:A(p) WHERE n:A|B AND n.p = 1 RETURN n",
            // The property occurs only under `XOR` or inside a non-boolean
            // expression: not a top-level predicate (live 2026.11).
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (false XOR n.title = 'Heat') RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' XOR n.title = 'Alien' RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE CASE WHEN n.title = 'Heat' THEN true ELSE false END RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE (n.title = 'Heat') = true RETURN n",
            // A TEXT hint compared against a value known not to be a string
            // (live 2026.11): a number, a signed number, a list holding a
            // non-string, a null.
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE 30 = n.age RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = -30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = null RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', null] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN [null] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN [1, 2] RETURN n",
        ] {
            let err = validate(query).unwrap_err();
            assert!(err.contains("cannot be fulfilled"), "{query}: {err}");
        }
    }

    /// The fulfillable shapes stay accepted: label on the pattern or
    /// asserted by a conjunction in WHERE, and an equality/range/IN/string
    /// predicate on the hinted property. The RANGE INDEX and TEXT INDEX
    /// hints pass through the same battery; `IS NOT NULL` (plain and RANGE
    /// serve it, TEXT does not) and the point bounding box (the plain hint
    /// only) are the predicates the kinds disagree on — the refusals are
    /// pinned in the rejected table.
    #[test]
    fn fulfillable_index_hints_are_accepted() {
        for query in [
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = 30 RETURN n",
            "MATCH (n) USING INDEX n:Person(name) WHERE n:Person AND n.name = 'Johan' RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.name STARTS WITH 'J' RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(name) WHERE n.name IN ['a', 'b'] RETURN n",
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            // `IS NOT NULL` is served from a RANGE index.
            "MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            "OPTIONAL MATCH (n:User) USING INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            "MATCH (n:User) USING RANGE INDEX n:User(email) WHERE n.email IS NOT NULL RETURN n",
            // A relationship hint names the type of its relationship pattern.
            "MATCH ()-[r:REL]->() USING INDEX r:REL(age) WHERE r.age > 1 RETURN r",
            // A bounding box over the hinted point property, corners free.
            "MATCH (p:Label) USING INDEX SEEK p:Label(prop) \
             WHERE point.withinBBox(p.prop, point({x:1, y:1}), point({x:2, y:2})) RETURN p",
            // A conjunctive label expression asserts both labels.
            "MATCH (n:A&B) USING INDEX n:A(p) WHERE n.p = 1 RETURN n",
            // The range-typed spelling: the LABS-1600 repro's shape.
            "MATCH (n:L1) USING RANGE INDEX n:L1(p1) WHERE n.p1 = 1 RETURN n",
            "MATCH (n:Person) USING RANGE INDEX n:Person(age) WHERE n.age > 30 RETURN n",
            // The text-typed spelling: the LABS-1608 repro's CONTAINS
            // shape, and an equality or `IN` against a string (or a value
            // that may be one at run time).
            "MATCH (n:L1) USING TEXT INDEX n:L1(p1) WHERE n.p1 CONTAINS 'a' RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = $name RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', 'Bob'] RETURN n",
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name IN $names RETURN n",
            // The predicate reached through `AND`, `OR`, `NOT` and
            // parentheses is top-level (live 2026.11).
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') RETURN n",
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (n.released > 1990 AND (n.title = 'Heat' OR false)) RETURN n",
        ] {
            assert!(validate(query).is_ok(), "{query}: {:?}", validate(query));
        }
    }

    /// 42N76 renders the hint as written: a typed hint (`RANGE INDEX`,
    /// `TEXT INDEX`) that cannot be served names its own spelling, not
    /// the plain one — one row per spelling, so a new kind is a row
    /// here, not a copy of the test.
    #[test]
    fn an_unfulfillable_typed_hint_names_its_spelling() {
        for spelling in ["RANGE INDEX", "TEXT INDEX"] {
            let err = validate(&format!(
                "MATCH (n:Person) USING {spelling} n:Person(name) \
                 WHERE n.lastname = 'Teleman' RETURN n"
            ))
            .unwrap_err();
            assert!(
                err.contains(&format!(
                    "USING {spelling} n:Person(name) cannot be fulfilled"
                )),
                "{spelling}: {err}"
            );
        }
    }
}
