//! Which expressions cannot raise: the one place the executor decides that an
//! expression's evaluation may be skipped on a row it will not keep. The
//! top-k window keys a candidate before it projects it, and an id-ordered
//! scan stops reading rows once its window is full; both would hide an error
//! the skipped evaluation raises, so each admits only what these predicates
//! prove cannot.

use std::collections::{BTreeMap, HashSet};

use relate_core::Value;
use relate_ir::{is_pred_op, BinaryOp, Expr, PathPattern, UnaryOp};
use relate_names::SmallName;

use crate::overlay::ExecGraph;
use crate::row::Row;

/// The variable of a bare `id(var)` call, the one spelling an id-ordered
/// scan recognizes (the planner's `scan_order` reads the same call).
pub(crate) fn id_call_variable(expr: &Expr) -> Option<&SmallName> {
    match expr {
        Expr::Function {
            name,
            distinct: false,
            args,
        } if name.with_str(|text| text.eq_ignore_ascii_case("id")) => match args.as_slice() {
            [Expr::Variable(var)] => Some(var),
            _ => None,
        },
        _ => None,
    }
}

/// The literal variants of `Expr` — the one spelling of the fact every
/// safety predicate in this module reads: a literal carries no name and
/// no store access, so evaluating it cannot raise on any row.
/// `RuntimeValue` — the front's folded temporal constant
/// (`date('1990-01-01')`, parsed once at lowering, never per row) — is
/// a literal leaf here: its evaluation is a plain value clone. A new
/// literal variant is added here, once.
fn is_literal(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Null
            | Expr::Bool(_)
            | Expr::Int(_)
            | Expr::Float(_)
            | Expr::String(_)
            | Expr::RuntimeValue(_)
    )
}

/// The root variable of a single-hop property read — the read-safety
/// vocabulary's one property shape, the canonical predicate every
/// safety grammar's `Property` arm consults with its own membership
/// test over the root. A deeper chain or any other root is `None`.
fn property_root(expr: &Expr) -> Option<&SmallName> {
    let Expr::Property { expr, .. } = expr else {
        return None;
    };
    match expr.as_ref() {
        Expr::Variable(name) => Some(name),
        _ => None,
    }
}

/// The single element variable referenced by a bare variable, single-hop
/// property read, or `id(var)` call — shared by [`cannot_fail_over_node`] and
/// [`collect_safe_element_vars`].
fn element_var(expr: &Expr) -> Option<&SmallName> {
    match expr {
        Expr::Variable(name) => Some(name),
        Expr::Property { .. } => property_root(expr),
        Expr::Function { .. } => id_call_variable(expr),
        _ => None,
    }
}

/// Whether `expr` cannot raise on any row of a scan that binds `var` to a
/// node: a literal, `var`, a property of `var`, or `id(var)`. No row in hand,
/// so the one variable the scan itself binds is the only one trusted.
pub(crate) fn cannot_fail_over_node(expr: &Expr, var: &SmallName) -> bool {
    is_literal(expr) || element_var(expr) == Some(var)
}

/// Whether `expr` cannot raise on any row whose referenced variables are all
/// guaranteed live graph elements (nodes or relationships). Appends any
/// referenced variable other than `primary` into `extra_vars` so the scan
/// site can verify every extra variable is bound by the pattern itself.
pub(crate) fn collect_safe_element_vars(
    expr: &Expr,
    primary: &SmallName,
    extra_vars: &mut Vec<SmallName>,
) -> bool {
    if is_literal(expr) {
        return true;
    }
    let Some(name) = element_var(expr) else {
        return false;
    };
    if name != primary && !extra_vars.contains(name) {
        extra_vars.push(name.clone());
    }
    true
}

/// Whether a `MATCH … WHERE` predicate cannot raise on any row whose pattern
/// binds every variable in `vars` to a live node or relationship.
pub(crate) fn where_cannot_fail_over_vars(
    predicate: &Expr,
    vars: &[&SmallName],
    params: &BTreeMap<String, Value>,
) -> bool {
    let operand_ok = |expr: &Expr| -> bool {
        is_literal(expr)
            || matches!(expr, Expr::Parameter(_) if expr.seek_value(params).is_some())
            || property_root(expr).is_some_and(|v| vars.contains(&v))
            || id_call_variable(expr).is_some_and(|v| vars.contains(&v))
    };
    match predicate {
        Expr::Binary {
            op: BinaryOp::And | BinaryOp::Or,
            left,
            right,
        } => {
            where_cannot_fail_over_vars(left, vars, params)
                && where_cannot_fail_over_vars(right, vars, params)
        }
        Expr::Binary { op, left, right }
            if is_pred_op(*op) && !matches!(op, BinaryOp::In | BinaryOp::Regex) =>
        {
            operand_ok(left) && operand_ok(right)
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => where_cannot_fail_over_vars(expr, vars, params),
        Expr::Unary {
            op: UnaryOp::IsNull | UnaryOp::IsNotNull,
            expr,
        } => operand_ok(expr),
        _ => false,
    }
}

/// Whether evaluating `expr` cannot raise on any row the body's own
/// patterns bind: a literal, a bound parameter (the one constant policy,
/// [`Expr::seek_value`] — an unbound one keeps the engine path that
/// raises on it), a variable read (a bound name is a lookup, never a
/// store access), or a single-hop property of a name `bound` carries.
/// The set is the caller's contract: only names proven to bind a
/// map-like value — a node, or a single-hop plain relationship — never
/// a var-length relationship's or quantified group's list binding, a
/// subpath or path name, whose property reads the engine raises on (the
/// EXISTS probe's exempt set, `map_like_bound_names`). A deeper
/// property chain is not proven: its root being a seek constant (a
/// parameter, another property read) proves the root is constant, not
/// that its value is map-like, and the engine raises on `b.id.name` and
/// `$p.id` over a scalar. A property read of any other name (an outer
/// name whose entity may have been deleted, a subscript, a function,
/// arithmetic) is not proven either, so the caller that skips the
/// evaluation keeps the engine path that performs it. The EXISTS
/// probe's trailing-`RETURN` decode reads this: the probe answers
/// existence without projecting, so it may consume a `RETURN` only
/// whose skipped items this proves cannot raise (the CLI's
/// auto-parameterization spells `RETURN 1` as `RETURN $__AUTO_INT_n__`,
/// so the parameter arm is the common case).
pub(crate) fn cannot_fail_over_bound_names(
    expr: &Expr,
    bound: &HashSet<SmallName>,
    params: &BTreeMap<String, Value>,
) -> bool {
    if is_literal(expr) {
        return true;
    }
    match expr {
        Expr::Variable(_) => true,
        Expr::Parameter(_) => expr.seek_value(params).is_some(),
        Expr::Property { .. } => property_root(expr).is_some_and(|name| bound.contains(name)),
        _ => false,
    }
}

/// Whether a `MATCH … WHERE` predicate cannot raise on any node `var` scans:
/// delegates to [`where_cannot_fail_over_vars`] over `&[var]`.
pub(crate) fn where_cannot_fail(
    predicate: &Expr,
    var: &SmallName,
    params: &BTreeMap<String, Value>,
) -> bool {
    where_cannot_fail_over_vars(predicate, &[var], params)
}

/// The one eligibility test for stopping a node scan early: the clause is a
/// single bare node pattern binding `var`, and its `WHERE` (clause or inline),
/// if any, cannot raise on a row past the page. The ladder reads it to route
/// the clause to the walker, and the walker's stop reads it again, so a clause
/// the walker runs for another reason never stops over a filter that could
/// raise.
pub(crate) fn is_bare_node_scan_of(
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    var: &SmallName,
    params: &BTreeMap<String, Value>,
) -> bool {
    let [path] = patterns else {
        return false;
    };
    let Some(node) = super::one_path::single_node_classic_shape(path) else {
        return false;
    };
    node.variable.as_ref() == Some(var)
        && node.properties.is_none()
        && [node.where_clause.as_ref(), where_clause]
            .into_iter()
            .flatten()
            .all(|predicate| where_cannot_fail(predicate, var, params))
}

/// Whether evaluating `expr` against `row` cannot raise: a literal, a bound
/// variable, a property read of a node, relationship, map or null, or `id()`
/// of a node, relationship or null. The one list the key-before-projection
/// path trusts to skip an expression on a row it rejects.
pub(crate) fn cannot_fail_on(expr: &Expr, row: &Row, graph: &ExecGraph<'_>) -> bool {
    // A property read raises on an entity deleted earlier in the statement, so
    // a bound node or relationship must still exist.
    let readable = |value: Option<&Value>| match value {
        Some(Value::Node(node)) => graph.node_exists(node.id),
        Some(Value::Relationship(rel)) => graph.rel_exists(rel.id),
        Some(Value::Map(_) | Value::Null) => true,
        _ => false,
    };
    if is_literal(expr) {
        return true;
    }
    match expr {
        Expr::Variable(name) => row.get_name(name).is_some(),
        Expr::Property { .. } => {
            property_root(expr).is_some_and(|name| readable(row.get_name(name)))
        }
        Expr::Function { .. } => id_call_variable(expr).is_some_and(|arg| {
            matches!(
                row.get_name(arg),
                Some(Value::Node(_) | Value::Relationship(_) | Value::Null)
            )
        }),
        _ => false,
    }
}

/// How a predicate expression may fail when evaluated over a single hop's
/// own variables (`own`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum PredicateSafety {
    /// Never raises a runtime error regardless of property types.
    RaiseFree,
    /// May only raise `InvalidArgumentType` on a non-boolean own-variable
    /// property value (`x.ok`, `NOT x.bad`, and `AND`/`OR`/`XOR` over them).
    BoolPropOnly,
    /// May raise arbitrary runtime errors (division by zero, arithmetic type
    /// errors, external variable reads, etc.).
    Fallible,
}

impl PredicateSafety {
    fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Fallible, _) | (_, Self::Fallible) => Self::Fallible,
            (Self::BoolPropOnly, _) | (_, Self::BoolPropOnly) => Self::BoolPropOnly,
            (Self::RaiseFree, Self::RaiseFree) => Self::RaiseFree,
        }
    }
}

/// Single recursive classifier over `Expr` from which both
/// [`cannot_raise_over`] and [`is_boolean_prop_predicate`] are derived.
fn classify_predicate(expr: &Expr, own: &dyn Fn(&str) -> bool) -> PredicateSafety {
    fn operand(e: &Expr, own: &dyn Fn(&str) -> bool) -> bool {
        match e {
            e if e.is_seek_const() => true,
            // Reading a bound name never raises; comparing it never does
            // either (incomparable values compare to null).
            Expr::Variable(_) => true,
            Expr::Property { .. } => property_root(e).is_some_and(|v| v.with_str(own)),
            _ => false,
        }
    }
    match expr {
        Expr::Null | Expr::Bool(_) => PredicateSafety::RaiseFree,
        Expr::Property { .. } => {
            if property_root(expr).is_some_and(|v| v.with_str(own)) {
                PredicateSafety::BoolPropOnly
            } else {
                PredicateSafety::Fallible
            }
        }
        Expr::Unary {
            op: UnaryOp::IsNull | UnaryOp::IsNotNull,
            expr,
        } => {
            if operand(expr, own) {
                PredicateSafety::RaiseFree
            } else {
                PredicateSafety::Fallible
            }
        }
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => classify_predicate(expr, own),
        Expr::Binary {
            op: BinaryOp::And | BinaryOp::Or | BinaryOp::Xor,
            left,
            right,
        } => classify_predicate(left, own).combine(classify_predicate(right, own)),
        Expr::Binary {
            op:
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Gt
                | BinaryOp::Lte
                | BinaryOp::Gte,
            left,
            right,
        } => {
            if operand(left, own) && operand(right, own) {
                PredicateSafety::RaiseFree
            } else {
                PredicateSafety::Fallible
            }
        }
        _ => PredicateSafety::Fallible,
    }
}

/// Whether evaluating the predicate `conjunct` can never raise, over whatever
/// the caller calls `own` (its element variables; no row in hand): a
/// boolean-typed expression — a boolean literal or null, `IS NULL` / `IS NOT
/// NULL`, `NOT` / `AND` / `OR` / `XOR` of such, or an equality / ordering
/// comparison between literals, parameters and properties of an own variable
/// (a comparison of incomparable values is null, never an error). A bare
/// variable or property in predicate position raises on a non-boolean; so do
/// `IN`, arithmetic, regex, functions and subqueries, and a property of an
/// outer binding.
pub(crate) fn cannot_raise_over(conjunct: &Expr, own: &dyn Fn(&str) -> bool) -> bool {
    classify_predicate(conjunct, own) == PredicateSafety::RaiseFree
}

/// Whether `expr` is a boolean-valued predicate built only from raise-free
/// predicates ([`cannot_raise_over`]) and own-variable property reads
/// (`x.ok`, `NOT x.bad`, and `AND`/`OR`/`XOR` combinations). Such predicates
/// can only raise `InvalidArgumentType` on a non-boolean property value, so
/// evaluating strictly forward from `start` preserves exact error semantics.
pub(crate) fn is_boolean_prop_predicate(expr: &Expr, own: &dyn Fn(&str) -> bool) -> bool {
    classify_predicate(expr, own) != PredicateSafety::Fallible
}

#[cfg(test)]
mod tests {
    use relate_front::parse_and_lower;
    use relate_ir::Clause;

    use super::*;

    /// Whether the lone `MATCH` of `cypher` is a bare node scan of `n` the
    /// walker may stop early.
    fn stoppable(cypher: &str) -> bool {
        let query = parse_and_lower(cypher).unwrap();
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &query.parts[0].clauses[0]
        else {
            panic!("the first clause is a MATCH");
        };
        is_bare_node_scan_of(
            patterns,
            where_clause.as_ref(),
            &SmallName::from("n"),
            &BTreeMap::new(),
        )
    }

    #[test]
    fn a_bare_scan_with_a_comparison_filter_may_stop() {
        assert!(stoppable("MATCH (n:N) RETURN n"));
        assert!(stoppable("MATCH (n:N) WHERE n.k > 3 AND n.k <> 9 RETURN n"));
    }

    #[test]
    fn a_filter_that_can_raise_never_stops_the_scan() {
        assert!(!stoppable("MATCH (n:N) WHERE 1 / (n.k - 1) > 0 RETURN n"));
        assert!(!stoppable("MATCH (n:N) WHERE n.k + 1 > 3 RETURN n"));
    }

    #[test]
    fn an_element_pattern_where_obeys_the_same_raise_safety() {
        // Single-node inline WHERE routes through the classic walker (REL8-3014),
        // so a raise-free inline predicate may stop while a fallible one cannot.
        assert!(stoppable("MATCH (n:N WHERE n.k > 3) RETURN n"));
        assert!(!stoppable("MATCH (n:N WHERE 1 / (n.k - 1) > 0) RETURN n"));
    }

    #[test]
    fn a_pattern_beyond_one_bare_node_never_stops_the_scan() {
        assert!(!stoppable("MATCH (n:N {k: 1}) RETURN n"));
        assert!(!stoppable("MATCH (n:N), (m:M) RETURN n"));
        assert!(!stoppable("MATCH (n:N)-[]->(m) RETURN n"));
        assert!(!stoppable("MATCH p = (n:N) RETURN n"));
    }

    /// REL8-2951: the bound-name safety grammar — the projections the
    /// EXISTS probe's trailing-`RETURN` decode may skip evaluating,
    /// because evaluating them cannot raise on any row the body's own
    /// patterns bind: a literal, a bound parameter, a variable, or a
    /// single-hop property of a name the caller's exempt set carries
    /// (a map-like binding only — the set's own walk lives in the
    /// probe). A deeper chain declines — its root being a seek
    /// constant proves constancy, not map-likeness (`b.id.name` reads
    /// `.name` over the store's integer, `$p.id` reads `.id` over a
    /// scalar) — and a property read of any other name (an outer name
    /// whose entity may have been deleted), arithmetic, functions and
    /// subscripts decline too, so those returns keep the engine path
    /// that performs the evaluation.
    #[test]
    fn the_bound_name_safety_grammar() {
        let bound: HashSet<SmallName> = [SmallName::from("b")].into();
        let params = BTreeMap::from([("p".to_string(), Value::Int(1))]);
        let safe = |cypher: &str| {
            let query = parse_and_lower(cypher).unwrap();
            let Clause::Return { items, .. } = query.parts[0].clauses.last().unwrap() else {
                panic!("{cypher}: the statement ends in a RETURN");
            };
            cannot_fail_over_bound_names(&items[0].expr, &bound, &params)
        };
        assert!(safe("MATCH (b) RETURN 1"));
        assert!(safe("MATCH (b) RETURN $p"));
        assert!(safe("MATCH (b) RETURN b"));
        assert!(safe("MATCH (b) RETURN b.id"));
        assert!(safe("MATCH (b) RETURN date('1990-01-01')"));
        assert!(!safe("MATCH (b) RETURN b.id.name"));
        assert!(!safe("MATCH (b) RETURN $p.id"));
        assert!(!safe("MATCH (b) RETURN $missing"));
        assert!(!safe("MATCH (b)-[r:R]->(c) RETURN r.id"));
        assert!(!safe("MATCH (b) RETURN b.id + 1"));
        assert!(!safe("MATCH (b) RETURN size(b.tags)"));
        assert!(!safe("MATCH (b) RETURN b.tags[0]"));
    }
}
