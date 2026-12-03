//! Compile-time checks decidable from *literal* operand types — plus the
//! temporal constructor family's declared result domain — and the
//! literal-type vocabulary ([`super::static_literal`]) they share:
//! boolean-operator operands, `IN` list operands, and quantifier-variable
//! arithmetic over a statically non-numeric list literal. The builtin-call
//! argument rules — `properties()` and the rest — live in
//! [`super::static_calls`]; page bounds live in [`super::page_bounds`], the
//! `reduce()` accumulator rule in [`super::static_reduce`]. Everything whose
//! type depends on runtime data is deliberately left to the runtime evaluator.

use relate_error::{EngineError, ErrorKind};
use relate_parser::{Clause, Expr};

use crate::ast::tree::{is_boolean_operator, walk_clause_list_tree_with_clauses, SubqueryDescent};

use super::static_arithmetic::check_quantifier_arithmetic;
use super::static_literal::{
    boolean_operand_check, is_concat_operator, is_regex_operator, reject_static_type_in,
    require_list_operand, require_static_type_kind, LiteralRule, STRING_DENIED,
    STRING_OR_LIST_OR_NULL, STRING_OR_NULL,
};
use super::static_reduce::{check_reduce_accumulator_type, check_reduce_temporal_arithmetic};

/// The one operand-mismatch sentence binding: the `InvalidArgumentType`
/// class the `require_static_type` gate carries, with the kind's
/// CamelCase name — the shape the operator arms' [`require_boolean_operand`]
/// and the WHERE root's temporal rejection both render.
fn boolean_mismatch(kind: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidArgumentType,
        format!("Type mismatch: expected Boolean but was {kind}"),
    )
}

/// One boolean position's operand contract, stated once: the rules'
/// authored rejections through the dispatcher
/// ([`super::static_literal::BooleanOperandCheck::reject`]) — the
/// operand-mismatch sentence (the literal rule's kind and the temporal
/// constructor's kind render one shape through [`boolean_mismatch`])
/// and the builtin rule's reference-server coercion sentence
/// (ADR-0715's, in the dispatcher). The operator arms read this;
/// positions that pin their own literal-rule sentence (`static_calls`'
/// `allReduce()` predicate) read [`boolean_operand_check`] and the
/// dispatcher directly.
fn require_boolean_operand(operand: &Expr) -> Result<(), EngineError> {
    boolean_operand_check(operand).reject(LiteralRule::Reject, boolean_mismatch)
}

/// `||` admits strings and lists, plus NULL. Its rejection carries the
/// `TypeError` class Neo4j reports for the concatenation mismatch,
/// not the `SyntaxError` the other static operand checks use.
fn require_string_or_list_literal_operand(operand: &Expr) -> Result<(), EngineError> {
    require_static_type_kind(
        operand,
        STRING_OR_LIST_OR_NULL,
        ErrorKind::InvalidConcatenationOperand,
        |ty| {
            format!(
                "Type mismatch: expected String or List but was {}",
                ty.name()
            )
        },
    )
}

/// `=~` compares strings; a statically-known non-string operand is the
/// compile-time 42001 live Neo4j reports (`WHERE a.age =~ 13`, cause 22NB1).
fn require_string_literal_operand(operand: &Expr) -> Result<(), EngineError> {
    require_static_type_kind(operand, STRING_OR_NULL, ErrorKind::UnexpectedSyntax, |ty| {
        format!("Type mismatch: expected String but was {}", ty.name())
    })
}

/// A range subscript is a list operation: a statically-known STRING operand
/// is the compile-time half of the single-index subscript's runtime
/// rejection — the one [`relate_core::SUBSCRIPT_LIST_OR_MAP_DETAIL`]
/// sentence, this layer choosing the class. Live Neo4j 2026.11 (Cypher 25)
/// reports the mismatch during semantic analysis (`Type mismatch: expected
/// List<T> but was String`), where Relate's runtime answered the substring.
/// Every other operand keeps its per-row slice: null and lists are answers,
/// an undecided type (a variable, a parameter) is the runtime's, and a
/// statically-known non-string literal already errors there — so the string
/// form's silent substring is this rule's one removal. The decision is
/// [`super::static_literal::reject_static_type_in`]'s, the deny-set gate
/// beside the allowed-set family.
fn reject_string_slice_operand(operand: &Expr) -> Result<(), EngineError> {
    reject_static_type_in(
        operand,
        STRING_DENIED,
        ErrorKind::InvalidArgumentType,
        || relate_core::SUBSCRIPT_LIST_OR_MAP_DETAIL.to_string(),
    )
}

/// Compile-time type checking for operators/functions whose operand type is
/// statically knowable: from a *literal*, or — the one exception — from the
/// temporal constructor family's declared result domain, which no argument
/// list can change. Live Neo4j rejects these during semantic analysis (a
/// compile-time `SyntaxError: InvalidArgumentType`), not at runtime — so
/// `RETURN NOT [1]`, `RETURN 1 IN 2`, and `RETURN properties(1)` are compile
/// errors. This validator reproduces exactly that boundary and leaves every
/// operand whose type is only known per row (a variable, a parameter, any
/// other function result, …) to the runtime evaluator, so no valid query is
/// affected. It rides the shared clause walk
/// ([`walk_clause_list_tree_with_clauses`]) over every clause shape's
/// expressions — the `MERGE` `ON CREATE`/`ON MATCH SET` values, `FOREACH`
/// lists, `CALL` arguments and `WHERE`, `SKIP`/`LIMIT` bounds and write-clause
/// property maps included — exactly as [`super::static_calls`]' pass does;
/// nested statement bodies stay opaque, because the validation battery already
/// visits each as its own node.
///
/// Covered:
/// - `NOT` / `AND` / `OR` / `XOR` require boolean operands — a literal of
///   another kind, or a temporal constructor call (whose declared result
///   domain is one temporal value or null, never a boolean), so the
///   absorbing-constant fold can no longer swallow the mismatch next to
///   `OR true` / `AND false`.
/// - `x IN <list>` requires a list right operand.
/// - `x IN <temporal constructor call>` rejects the same way: the family's
///   declared result domain is one temporal value or null, never a list.
pub fn validate_static_operator_types(clauses: &[Clause]) -> Result<(), EngineError> {
    walk_clause_list_tree_with_clauses(
        clauses,
        SubqueryDescent::Opaque,
        &mut check_static_operator_types,
        &mut check_where_root,
    )
}

/// ADR-0715's predicate-position roots: the `WHERE` of a `MATCH`, `WITH`
/// or `CALL … YIELD … WHERE` (the one table: [`Clause::predicate_where`])
/// is itself a boolean position, so its root expression answers the same
/// builtin-list rejection the operator operands get, and — since the
/// temporal-constructor rule joined the policy — the same
/// operand-mismatch rejection: a bare `WHERE date('2024-01-01')` is the
/// compile-time `Type mismatch` live's semantic analysis reports, not a
/// runtime TypeError one operator short. The *literal* half of the
/// policy is deliberately still excluded here: that root rejection is
/// the planner's own (its 42N06 SyntaxError class is pinned), so a bare
/// `WHERE 1` keeps the planner's sentence. Nested boolean positions
/// inside the root (an `AND`, a `NOT`) are the expression visitor's. A
/// path pattern's own per-element `WHERE` is deliberately out of scope
/// (ADR-0715): it is a row-level predicate inside the pattern, evaluated
/// like the dynamically-typed shapes, and no reference rejection pins it.
fn check_where_root(clause: &Clause) -> Result<(), EngineError> {
    if let Some(expr) = clause.predicate_where() {
        boolean_operand_check(expr).reject(LiteralRule::LeaveToThePlanner, boolean_mismatch)?;
    }
    Ok(())
}

/// The per-node visitor for [`validate_static_operator_types`].
fn check_static_operator_types(e: &Expr) -> Result<(), EngineError> {
    match e {
        Expr::Unary(u) if is_boolean_operator(u.op) => require_boolean_operand(&u.expr)?,
        // `||` concatenates strings or lists; any other statically-known
        // literal operand is the compile-time type mismatch live Neo4j
        // reports (42001 with cause 22NB1: "expected to be STRING or LIST
        // but was 'INTEGER'").
        Expr::Binary(b) if is_concat_operator(b.op) => {
            require_string_or_list_literal_operand(&b.left)?;
            require_string_or_list_literal_operand(&b.right)?;
        }
        Expr::Binary(b) if is_boolean_operator(b.op) => {
            require_boolean_operand(&b.left)?;
            require_boolean_operand(&b.right)?;
        }
        // `=~` compares strings; a statically-known non-string operand is
        // the compile-time 42001 live Neo4j reports
        // (`WHERE a.age =~ 13`, cause 22NB1).
        Expr::Comparison(c) if is_regex_operator(c.op) => {
            require_string_literal_operand(&c.left)?;
            require_string_literal_operand(&c.right)?;
        }
        // The `IN` list rule: one position contract, both halves stated in
        // the shared `require_list_operand` gate.
        Expr::In(ie) => require_list_operand(&ie.list, "IN requires a list")?,
        // The range-subscript string rule: `expr[from..to]` over a
        // statically-known STRING operand is the compile-time list
        // requirement; the single-index form keeps its runtime rejection.
        Expr::Subscript(s) if s.slice => reject_string_slice_operand(&s.expr)?,
        // A list quantifier's arithmetic rule: its decision lives in
        // `static_arithmetic` beside every piece it reads.
        Expr::Quantifier(q) => check_quantifier_arithmetic(q)?,
        // The `reduce` static rules, one arm per policy in
        // `static_reduce`: the temporal-arithmetic fault (probed 2026.10.1,
        // `reduce(a = 1, b in [date()] | a + b)` -> 42001 SyntaxError) and
        // the accumulator/body unification (`reduce(a = 1, b in ['s'] |
        // 's')` -> 22G03). Only statically decidable shapes qualify; every
        // other operand shape keeps the executor's runtime TypeError.
        Expr::Reduce(r) => {
            check_reduce_temporal_arithmetic(r)?;
            check_reduce_accumulator_type(r)?;
        }
        _ => {}
    }
    Ok(())
}

/// Parse `query`, run only the narrow static operator/type pass, and return
/// its verdict. The one test entry point for this pass; the sibling static
/// rules' tests call it too rather than re-encoding the call.
#[cfg(test)]
pub(super) fn parse_and_check_static_ops(query: &str) -> Result<(), EngineError> {
    let stmt = relate_parser::parse(query).expect("parse");
    validate_static_operator_types(&stmt.clauses)
}

/// The shared contract every static-rule rejection asserts, stated once:
/// the refusal is compile-time (a `Semantic` error) under the rule's own
/// kind. Returns the error so each rule's test adds only its own facet on
/// top (the detail it carries, the class it maps to). The one home, beside
/// the pass's own entry point — the sibling rules' test helpers
/// (`static_reduce`'s temporal-fault assert) call it too.
#[cfg(test)]
pub(super) fn static_rejection(query: &str, kind: ErrorKind) -> EngineError {
    let err = parse_and_check_static_ops(query)
        .expect_err(&format!("`{query}` must be rejected statically"));
    assert!(
        matches!(err, EngineError::Semantic { .. }),
        "`{query}` must fail at compile time (Semantic), got {err:?}"
    );
    assert_eq!(err.kind(), kind, "`{query}` must carry the {kind:?} detail");
    err
}

#[cfg(test)]
mod tests;
