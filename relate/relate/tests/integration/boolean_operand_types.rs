//! Boolean-operator operands whose type the temporal constructor family
//! declares, engine-visible: a constructor call next to `OR true` — the
//! absorbing constant whose evaluation-time fold used to swallow the
//! runtime type error, the finding's two shapes — and beside every other
//! boolean operator is the compile-time `Type mismatch: expected Boolean
//! but was <Kind>` the reference server's semantic analysis reports,
//! while a dynamically typed operand (the constructor's result through a
//! variable, a parameter, an aggregating call) keeps its runtime answer.
//! The class split (compile-time SyntaxError vs runtime TypeError) is
//! pinned in `compile_time_error_classes.rs`; the F110/F1 fold and
//! unbound-variable pins live in `misc_tail_forms.rs` and
//! `undefined_variable.rs`.

use crate::common;

use common::{connection, date_value, params, refused_literal, run_with_params, scalar_one};
use relate::Value;

/// Every temporal constructor kind, both `OR` operand orders and the
/// other three boolean operators, rejects at compile time naming its own
/// kind — the pinned expectation hand-spelled once (a pin must not
/// compose its expectation from the production helper it pins).
#[test]
fn temporal_constructor_boolean_operands_reject_naming_their_kind() {
    let mut conn = connection();
    let pinned =
        |kind: &str| format!("InvalidArgumentType: Type mismatch: expected Boolean but was {kind}");
    for (statement, kind) in [
        // The finding's two shapes: the fold can no longer swallow these.
        ("RETURN date('2024-02-29') OR true AS c", "Date"),
        ("RETURN true OR date('2024-02-29') AS c", "Date"),
        ("RETURN time('10:15') OR true AS c", "Time"),
        ("RETURN localtime('10:15') OR true AS c", "LocalTime"),
        (
            "RETURN datetime('2024-02-29T10:15') OR true AS c",
            "DateTime",
        ),
        (
            "RETURN localdatetime('2024-02-29T10:15') OR true AS c",
            "LocalDateTime",
        ),
        ("RETURN duration('P14DT16H12M') OR true AS c", "Duration"),
        // An alias spelling canonicalizes to its kind.
        ("RETURN local_time('10:15') OR true AS c", "LocalTime"),
        (
            "RETURN zoned_datetime('2024-02-29T10:15') OR true AS c",
            "DateTime",
        ),
        // The never-absorbing operators reject the same way — one phase
        // earlier than the runtime rejection they carried before.
        ("RETURN date('2024-02-29') AND true AS c", "Date"),
        ("RETURN date('2024-02-29') XOR true AS c", "Date"),
        ("RETURN NOT date('2024-02-29') AS c", "Date"),
        // The dead operand of the fold's mirror side.
        ("RETURN date('2024-02-29') AND false AS c", "Date"),
        // The literal rule shares the sentence and the CamelCase kind
        // rendering (live's own spelling) — pinned here so the one
        // binding's change is engine-visible, not incidental.
        ("RETURN 1 OR true AS c", "Integer"),
        ("RETURN true AND 's' AS c", "String"),
        ("RETURN NOT [1] AS c", "List"),
    ] {
        let err = refused_literal(&mut conn, statement).to_string();
        let want = pinned(kind);
        assert!(
            err.contains(&want),
            "`{statement}` must carry `{want}`, got {err}"
        );
    }
}

/// The rule reaches every clause shape's expressions through the shared
/// walk: a `WHERE` operand — the bare root included, matching its nested
/// forms — a write-clause property map, a `MERGE` `ON CREATE SET` value
/// and a `FOREACH` list all reject, the positions the literal rule's own
/// coverage test pins for its kinds.
#[test]
fn the_temporal_operand_rule_reaches_every_clause_shape() {
    let mut conn = connection();
    for statement in [
        "WITH 1 AS x WHERE true OR date('2024-01-01') RETURN x",
        // The bare WHERE root: the same compile-time mismatch its nested
        // forms get, where the pre-fix engine reached for the runtime
        // TypeError.
        "MATCH (n) WHERE date('2024-01-01') RETURN n",
        "WITH 1 AS x WHERE date('2024-01-01') RETURN x",
        "CREATE (n {flag: date('2024-01-01') OR true})",
        "MERGE (n:Person {id: 1}) ON CREATE SET n.flag = NOT date('2024-01-01')",
        "FOREACH (x IN NOT date('2024-01-01') | CREATE (n {v: 1}))",
    ] {
        let err = refused_literal(&mut conn, statement).to_string();
        assert!(
            err.contains("Type mismatch: expected Boolean but was Date"),
            "`{statement}` must carry the Date mismatch, got {err}"
        );
    }
    // The boolean position `allReduce()`'s predicate occupies reads the
    // same classifier under its own sentence.
    let err = refused_literal(
        &mut conn,
        "RETURN allReduce(acc = 0, x IN [1, 2] | acc + x, date('2024-01-01')) AS r",
    )
    .to_string();
    assert!(
        err.contains("allReduce() predicate must be boolean"),
        "the allReduce predicate keeps its own sentence, got {err}"
    );
}

/// The operands the rule must leave answering: a temporal value that
/// reaches the operator through a *variable* or a parameter is
/// runtime-decided — beside an absorbing constant the fold still skips
/// its value, answering the constant — and an aggregating call is
/// neither a temporal constructor nor a list-returning builtin, so the
/// `count(*) OR true` fold pin (misc_tail_forms.rs) keeps its answer.
/// A bare temporal value in a *projection* is the point of the query:
/// the row asserts its shape only — a hand-built expectation would
/// re-derive the constructor's exact value from the production path
/// under test.
#[test]
fn dynamically_typed_boolean_operands_keep_their_answers() {
    let mut conn = connection();
    for query in [
        "WITH date('2024-01-01') AS d RETURN true OR d AS c",
        "UNWIND [date('2024-01-01')] AS d RETURN d OR true AS c",
        "MATCH (n:Person) RETURN (count(*) OR true) AS v",
    ] {
        assert_eq!(scalar_one(&mut conn, query), Value::Bool(true), "`{query}`");
    }
    // The constructor in a non-boolean position is untouched.
    assert!(matches!(
        scalar_one(&mut conn, "RETURN date('2024-02-29') AS c"),
        Value::Temporal(_)
    ));
    // A parameter operand is runtime-decided: a bound date folds away
    // beside the absorbing constant instead of rejecting, and a bound
    // boolean answers — the deprecated per-row conversion's domain.
    for value in [date_value("2024-02-29"), Value::Bool(false)] {
        let result = run_with_params(
            &mut conn,
            "RETURN $p OR true AS c",
            params(&[("p", value.clone())]),
        );
        assert_eq!(result.rows, vec![vec![Value::Bool(true)]], "$p = {value:?}");
    }
}
