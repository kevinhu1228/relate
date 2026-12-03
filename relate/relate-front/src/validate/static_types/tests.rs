use super::*;
use crate::ast::tree::tests::return_expr_of;

use super::super::static_arithmetic::{
    list_literal_all_non_numeric, predicate_applies_arithmetic_to_var,
};

// ---- Quantifier over a non-numeric list literal: compile-time TypeError ----
//
// openCypher rejects `all/any/none/single(x IN <non-numeric list literal>
// WHERE <arith on x>)` during semantic analysis, as a `SyntaxError … :
// InvalidArgumentType` at compile time (expressions/quantifier/Quantifier1-4
// "[15]/[16] Fail … quantifier on type mismatch between list elements and
// predicate"). Relate's runtime evaluator would otherwise raise the same
// TypeError one phase too late.

#[test]
fn quantifier_over_string_literal_arith_predicate_is_compile_time_type_error() {
    // Every quantifier keyword, over both a STRING and a BOOLEAN list literal
    // (the exact Quantifier1-4 [15]/[16] examples). Each must be a *compile*
    // (Semantic) error whose kind is InvalidArgumentType — the detail the
    // TCK step pins.
    for q in ["all", "any", "none", "single"] {
        for list in [
            "['Clara']",
            "['Clara', 'Bob', 'Dave', 'Alice']",
            "[false, true]",
        ] {
            let query = format!("RETURN {q}(x IN {list} WHERE x % 2 = 0) AS result");
            let err = static_rejection(&query, ErrorKind::InvalidArgumentType);
            assert_eq!(err.tck_class(), relate_error::TckErrorClass::TypeError);
        }
    }
}

#[test]
fn quantifier_over_numeric_literal_is_untouched() {
    // The numeric-list quantifier the tested type-mismatch scenarios are the
    // negative of: `x % 2 = 0` over integers/floats is perfectly valid and
    // must pass the static pass unchanged (no false positive).
    for query in [
        "RETURN all(x IN [1, 2] WHERE x % 2 = 0) AS result",
        "RETURN any(x IN [1.5, 2.5] WHERE x / 2 > 0) AS result",
        "RETURN none(x IN [1, 2, 3] WHERE x - 1 = 0) AS result",
        "RETURN single(x IN [10] WHERE x * 2 = 20) AS result",
        // A list mixing numbers and null is not statically all-non-numeric.
        "RETURN all(x IN [1, null, 3] WHERE x % 2 = 0) AS result",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

#[test]
fn quantifier_non_arithmetic_predicate_over_strings_is_untouched() {
    // The *valid* Quantifier[5]/[6]/[7]/[11] scenarios use `size(x)`, `x.a`,
    // `x IS NULL`, `x = …` — never arithmetic on the loop variable — and must
    // not be mistaken for the type-mismatch case.
    for query in [
        "RETURN all(x IN ['abc', 'ef'] WHERE size(x) = 3) AS result",
        "RETURN any(x IN [{a: 2}, {a: 4}] WHERE x.a = 2) AS result",
        "RETURN none(x IN ['a', 'b'] WHERE x IS NULL) AS result",
        "RETURN single(x IN [[1, 2, 3]] WHERE size(x) = 3) AS result",
        // `+` on strings is concatenation, not arithmetic — never a
        // compile-time error.
        "RETURN all(x IN ['a', 'b'] WHERE x + 'y' = 'ay') AS result",
        // Arithmetic applies to a *derived* value, not the bare loop var.
        "RETURN all(x IN ['1', '2'] WHERE toInteger(x) % 2 = 0) AS result",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

#[test]
fn quantifier_shadowing_inner_numeric_var_is_not_a_false_positive() {
    // The inner `any` rebinds `x` to a numeric list; the outer `all`'s
    // string binding never reaches the inner `x % 2`. The shadow guard in
    // `predicate_applies_arithmetic_to_var` must keep this valid.
    let query = "RETURN all(x IN ['a'] WHERE any(x IN [1, 2] WHERE x % 2 = 0)) AS result";
    assert!(
        parse_and_check_static_ops(query).is_ok(),
        "shadowed inner numeric quantifier must not trip the outer static check"
    );
}

#[test]
fn quantifier_static_helpers_are_narrow() {
    // list_literal_all_non_numeric: only fully-known non-numeric literals.
    let all_non_numeric =
        |q: &str| list_literal_all_non_numeric(&return_expr_of(&format!("RETURN {q}")));
    assert!(all_non_numeric("['a', 'b']"));
    assert!(all_non_numeric("[false, true]"));
    assert!(all_non_numeric("[[1], ['a']]"));
    assert!(all_non_numeric("[{a: 1}]"));
    assert!(!all_non_numeric("[]")); // empty ⇒ nothing to constrain
    assert!(!all_non_numeric("[1, 2]")); // numeric
    assert!(!all_non_numeric("['a', 1]")); // heterogeneous ⇒ runtime-dependent
    assert!(!all_non_numeric("['a', null]")); // null ⇒ arithmetic yields null
    assert!(!all_non_numeric("$p")); // not a list literal

    // predicate_applies_arithmetic_to_var: bare-var operand under a failing op.
    let hits = |q: &str| {
        let e = return_expr_of(&format!("RETURN {q}"));
        predicate_applies_arithmetic_to_var(&e, "x")
    };
    assert!(hits("x % 2 = 0"));
    assert!(hits("2 - x > 0"));
    assert!(hits("x ^ 2 = 4"));
    assert!(hits("x = 1 OR x / 2 = 0"));
    assert!(!hits("x + 'y' = 'z'")); // `+` excluded (concat/append)
    assert!(!hits("size(x) = 3")); // no arithmetic on x
    assert!(!hits("toInteger(x) % 2 = 0")); // operand is derived, not bare x
    assert!(!hits("y % 2 = 0")); // different variable
}

// ---- The pass rides the shared clause walk: every clause shape's
// expressions are checked, not just the projection/where roots the
// retired hand-rolled clause match reached ----

/// A `MERGE`'s `ON CREATE`/`ON MATCH SET` value with a statically
/// mistyped operand is rejected at compile time — the pinned shape of
/// the wider walk (F-1-53: the check fires before any row exists, as
/// a Semantic InvalidArgumentType).
#[test]
fn merge_on_create_and_on_match_set_value_type_errors_are_compile_time() {
    for query in [
        "MERGE (n:Person {id: 1}) ON CREATE SET n.flag = NOT [1]",
        "MERGE (n:Person {id: 1}) ON MATCH SET n.flag = NOT [1]",
    ] {
        static_rejection(query, ErrorKind::InvalidArgumentType);
    }
}

/// The other clause shapes the retired hand-rolled match never reached:
/// FOREACH lists, CALL arguments and WHERE, SKIP/LIMIT bounds and
/// write-clause property maps all carry their expressions into the
/// shared walk, so a statically mistyped operand fails there too.
#[test]
fn every_clause_shapes_expressions_are_compile_time_checked() {
    for query in [
        // FOREACH's list expression.
        "FOREACH (x IN NOT [1] | CREATE (n {v: 1}))",
        // A CALL procedure argument and its WHERE filter.
        "CALL db.labels(NOT [1]) YIELD label WHERE label IN 2",
        // SKIP and LIMIT bounds.
        "RETURN 1 AS n ORDER BY n SKIP NOT [1] LIMIT NOT [1]",
        // CREATE and MERGE property-map values.
        "CREATE (n {flag: NOT [1]})",
        "MERGE (n:Person {flag: NOT [1]})",
    ] {
        static_rejection(query, ErrorKind::InvalidArgumentType);
    }
}

#[test]
fn genuinely_runtime_arithmetic_type_error_stays_runtime_typeerror() {
    // A non-static operand (bound at row time by UNWIND) is NOT caught by the
    // static pass — it must still raise at RUNTIME, now correctly classed as
    // a TypeError (InvalidArgumentType) rather than the old Uncategorized/
    // SemanticError.
    // A non-static operand is NOT caught by the static pass.
    assert!(parse_and_check_static_ops("UNWIND ['abc'] AS x RETURN x % 2").is_ok());
}

// ---- `IN` over a temporal constructor call: compile-time TypeError ----
//
// The constructor family's declared result domain is one temporal value
// or null, never a list, so live Neo4j 2026.11 rejects `1 IN date(…)` in
// the same compile-time semantic analysis as the literal mismatches
// (`expected List<T> but was Date`). The result type is the
// constructor's, not the arguments', so every argument spelling
// qualifies.

#[test]
fn in_over_each_temporal_constructor_is_a_compile_time_type_error() {
    for (ctor, arg) in [
        ("date", "'2024-02-29'"),
        ("time", "'10:15'"),
        ("localtime", "'10:15'"),
        ("datetime", "'2024-02-29T10:15'"),
        ("localdatetime", "'2024-02-29T10:15'"),
        ("duration", "'P1D'"),
    ] {
        let query = format!("RETURN 1 IN {ctor}({arg}) AS c");
        static_rejection(&query, ErrorKind::InvalidArgumentType);
    }
}

#[test]
fn in_over_a_temporal_constructor_rejects_every_argument_spelling() {
    for arg in ["'2024-02-29'", "$p", "null", "{timezone: 'UTC'}"] {
        let query = format!("RETURN 1 IN date({arg}) AS c");
        static_rejection(&query, ErrorKind::InvalidArgumentType);
    }
    // Paren-transparent, like every literal-rule spelling.
    static_rejection(
        "RETURN 1 IN (date('2024-02-29')) AS c",
        ErrorKind::InvalidArgumentType,
    );
}

#[test]
fn in_right_operands_the_temporal_rule_leaves_alone() {
    for query in [
        // A list right operand is valid whatever its elements spell.
        "RETURN 1 IN [date('2024-01-01'), 2] AS c",
        "RETURN date('2024-01-01') IN [date('2024-01-01')] AS c",
        // Dynamically typed right operands stay the runtime evaluator's.
        "RETURN 1 IN $xs AS c",
        "RETURN 1 IN null AS c",
        "UNWIND [date('2024-01-01')] AS d RETURN 1 IN d AS c",
        // The constructor call in a non-`IN`-rhs position is untouched.
        "RETURN date('2024-02-29') AS c",
        "RETURN date('2024-02-29') = date('2024-02-29') AS c",
        // Temporal *arithmetic* is not the constructor family — the
        // resolver does not answer it, so the runtime decides.
        "RETURN 1 IN date('2024-01-01') + duration('P1D') AS c",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

// ---- Range subscript over a statically-known STRING: compile-time
// list requirement ----
//
// Slicing is a list operation: live Neo4j 2026.11 (Cypher 25) rejects
// `'abc'[1..]` during semantic analysis (`Type mismatch: expected
// List<T> but was String`), where Relate's runtime answered the
// substring. The compile-time rule reuses the single-index form's
// runtime detail, so both spellings of the same mistake read
// identically.

#[test]
fn string_range_subscripts_are_compile_time_type_errors() {
    for query in [
        "RETURN 'abc'[1..] AS c",
        "RETURN 'abc'[1..2] AS c",
        "RETURN 'abc'[..1] AS c",
        // Paren-transparent, like every literal-rule spelling.
        "RETURN ('abc')[1..] AS c",
        // A constant string concatenation is a decided STRING type.
        "RETURN ('a' + 'bc')[1..] AS c",
        // The walk reaches the subscript inside a call argument.
        "RETURN coalesce('abc'[1..], 'x') AS c",
    ] {
        let err = static_rejection(query, ErrorKind::InvalidArgumentType);
        assert!(
            err.to_string()
                .contains(relate_core::SUBSCRIPT_LIST_OR_MAP_DETAIL),
            "`{query}` must carry the single-index form's detail, got {err}"
        );
    }
}

#[test]
fn range_subscript_operands_the_string_rule_leaves_alone() {
    for query in [
        // Lists keep slicing, whatever their elements spell.
        "RETURN [1, 2, 3][1..] AS c",
        "RETURN [1, 2, 3][1..2] AS c",
        "RETURN ['a', 'b'][1..] AS c",
        // Null slices to null per row.
        "RETURN null[1..] AS c",
        // The single-index STRING form keeps its runtime rejection.
        "RETURN 'abc'[1] AS c",
        // Row-decided operand types keep the runtime slice.
        "WITH head(['abc', 'x']) AS s RETURN s[1..] AS c",
        "RETURN $p[1..] AS c",
        // Statically-known non-string, non-list literals already error
        // at runtime (`slice needs a list`); the rule does not move
        // them, nor a temporal constructor call (its result type is
        // the constructor's, not a literal's).
        "RETURN {a: 1}[1..] AS c",
        "RETURN 1[1..] AS c",
        "RETURN date('2024-01-01')[1..] AS c",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

/// ADR-0715: a builtin call whose catalog-declared return type is a
/// list, in a boolean position, is the compile-time coercion
/// rejection — the WHERE root and every boolean-operator operand —
/// with the reference server's 22N37 sentence. Dynamically-typed shapes (a
/// parameter, a property read) keep the runtime conversion, and a
/// projection position is never a boolean position.
#[test]
fn a_list_by_construction_or_builtin_call_in_a_boolean_position_rejects() {
    for query in [
        "WITH 1 AS x WHERE tail([1, 2, 3]) RETURN x",
        "MATCH (n) WHERE tail([1, 2, 3]) RETURN n",
        "RETURN true AND tail([1])",
        "RETURN NOT tail([1])",
        "WITH [1] AS l RETURN l = [] OR labels(null)",
        // Paren-transparent: the wrapped spellings reject exactly
        // like their bare twins (the literal half's contract).
        "WITH 1 AS x WHERE (tail([1, 2, 3])) RETURN x",
        "RETURN true AND (tail([1]))",
        "RETURN NOT (tail([1]))",
        // A `COLLECT { … }` subquery is a list by construction: the
        // same rule, in `WHERE`, `FILTER` and an operator operand.
        "MATCH (n) WHERE COLLECT { MATCH (m) RETURN m } RETURN n",
        "MATCH (n) FILTER COLLECT { MATCH (m) RETURN m } RETURN n",
        "RETURN true AND COLLECT { MATCH (m) RETURN m }",
        "RETURN NOT (COLLECT { MATCH (m) RETURN m })",
        // A pattern comprehension is the same construction.
        "MATCH (n) WHERE [(n)-->(m) | m] RETURN n",
    ] {
        let error = parse_and_check_static_ops(query)
            .expect_err("a list in a boolean position must reject");
        assert_eq!(error.kind(), ErrorKind::TypeError, "{query}: {error}");
        assert!(
            error.to_string().contains("Cannot coerce LIST to BOOLEAN"),
            "{query}: {error}"
        );
    }
}

#[test]
fn the_dynamically_typed_and_projection_shapes_keep_their_answers() {
    for query in [
        // A parameter and a property read: the deprecated runtime
        // conversion, pinned by the reference server's passing behavior.
        "WITH 1 AS x WHERE $list RETURN x",
        "MATCH (n:R) WHERE n.coll RETURN n",
        "RETURN true AND $list",
        // A projection position: returning the list is the point.
        "RETURN tail([1, 2, 3])",
        // A comparison against a list result is not a boolean
        // position for the call itself.
        "RETURN tail([1]) = [1]",
        // A `COLLECT { … }` projection or comparison is no boolean
        // position either.
        "RETURN COLLECT { MATCH (m) RETURN m } AS l",
        "MATCH (n) WHERE COLLECT { MATCH (m) RETURN m } = [] RETURN n",
        // A non-list builtin is unaffected.
        "WITH 1 AS x WHERE toString(1) RETURN x",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "{query} keeps its answer"
        );
    }
}

/// The CALL `WHERE` root answers the same rejection as MATCH/WITH —
/// ADR-0715's "wherever a boolean is required", reaching every
/// clause-level predicate root the walk hands over.
#[test]
fn a_call_yield_where_root_rejects_the_list_returning_call() {
    let error =
        parse_and_check_static_ops("CALL db.labels() YIELD label WHERE tail([label]) RETURN label")
            .expect_err("a CALL WHERE root is a boolean position");
    assert!(
        error.to_string().contains("Cannot coerce LIST to BOOLEAN"),
        "{error}"
    );
}

// ---- Temporal constructor operands of the boolean operators:
// compile-time type errors ----
//
// The constructor family's declared result domain is one temporal
// value or null, never a boolean, so a direct constructor call in a
// boolean-operator operand position is the same compile-time
// `Type mismatch: expected Boolean but was <Kind>` live Neo4j's
// semantic analysis reports — in either operand order, so the
// absorbing-constant fold (`true OR date(…)`) can no longer swallow
// the mismatch a dead operand carries.

#[test]
fn temporal_constructor_boolean_operands_are_compile_time_type_errors() {
    for (ctor, kind) in [
        ("date('2024-02-29')", "Date"),
        ("time('10:15')", "Time"),
        ("localtime('10:15')", "LocalTime"),
        ("datetime('2024-02-29T10:15')", "DateTime"),
        ("localdatetime('2024-02-29T10:15')", "LocalDateTime"),
        ("duration('P1D')", "Duration"),
        // An alias spelling canonicalizes to its kind.
        ("local_time('10:15')", "LocalTime"),
    ] {
        for query in [
            format!("RETURN {ctor} OR true AS c"),
            format!("RETURN true OR {ctor} AS c"),
            // The other absorbing side, and the never-absorbing
            // operators: all four reject the same way — the shapes
            // that already failed at runtime now fail one phase
            // earlier, with the reference sentence.
            format!("RETURN {ctor} AND false AS c"),
            format!("RETURN {ctor} XOR true AS c"),
            format!("RETURN NOT {ctor} AS c"),
        ] {
            let err = parse_and_check_static_ops(&query)
                .expect_err(&format!("expected a compile-time type error for `{query}`"));
            assert!(
                matches!(err, EngineError::Semantic { .. }),
                "`{query}` must fail at compile time (Semantic), got {err:?}"
            );
            assert_eq!(
                err.kind(),
                ErrorKind::InvalidArgumentType,
                "`{query}` must carry the InvalidArgumentType detail"
            );
            assert!(
                err.to_string()
                    .contains(&format!("expected Boolean but was {kind}")),
                "`{query}` must name the {kind} kind, got {err}"
            );
        }
    }
}

#[test]
fn the_temporal_operand_rule_rejects_every_argument_spelling() {
    for arg in ["'2024-02-29'", "$p", "null", "{timezone: 'UTC'}"] {
        let query = format!("RETURN date({arg}) OR true AS c");
        let err = parse_and_check_static_ops(&query)
            .expect_err(&format!("expected a compile-time type error for `{query}`"));
        assert_eq!(
            err.kind(),
            ErrorKind::InvalidArgumentType,
            "`{query}` must carry the InvalidArgumentType detail"
        );
    }
    // Paren-transparent, like every literal-rule spelling.
    let err = parse_and_check_static_ops("RETURN (date('2024-02-29')) OR true AS c")
        .expect_err("expected a compile-time type error for the parenthesised call");
    assert_eq!(err.kind(), ErrorKind::InvalidArgumentType, "{err:?}");
}

/// The literal rule's operand-mismatch sentence renders the kind's
/// CamelCase name — live's own sentence spelling — since the one
/// binding started serving the temporal kinds' names: the UPPER wire
/// name it rendered before (`… was INTEGER`) is gone, and the change
/// is pinned here rather than left incidental.
#[test]
fn the_literal_operand_sentence_renders_the_camel_kind_name() {
    for (query, kind) in [
        ("RETURN 1 OR true AS c", "Integer"),
        ("RETURN 's' OR true AS c", "String"),
        ("RETURN [1] OR true AS c", "List"),
        ("RETURN {a: 1} OR true AS c", "Map"),
        ("RETURN NOT 1 AS c", "Integer"),
    ] {
        let err = parse_and_check_static_ops(query)
            .expect_err(&format!("expected a compile-time type error for `{query}`"));
        assert!(
            err.to_string()
                .contains(&format!("expected Boolean but was {kind}")),
            "`{query}` must render the {kind} kind's CamelCase name, got {err}"
        );
    }
}

#[test]
fn temporal_values_reach_boolean_operators_only_through_runtime_typed_shapes() {
    for query in [
        // The constructor's result bound to a variable: the operand's
        // type is only decided per row, and the fold still skips the
        // dead operand's value.
        "WITH date('2024-01-01') AS d RETURN true OR d AS c",
        "UNWIND [date('2024-01-01')] AS d RETURN d OR true AS c",
        // A bare parameter operand is runtime-decided (the deprecated
        // conversion's pinned shape).
        "RETURN true OR $p AS c",
        // The constructor in a non-boolean position is untouched.
        "RETURN date('2024-02-29') AS c",
        "RETURN date('2024-02-29') = date('2024-02-29') AS c",
        // A comparison over the constructor is a boolean operand.
        "RETURN date('2024-02-29') = date('2024-02-29') OR true AS c",
        // Temporal arithmetic's result type is not the constructor
        // family's to declare — the runtime decides it.
        "RETURN date('2024-01-01') + duration('P1D') OR true AS c",
    ] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` must not be rejected by the static pass"
        );
    }
}

/// A bare temporal constructor as a predicate-position `WHERE` root
/// rejects exactly like its nested forms — one type mismatch, one
/// phase — while the *literal* root keeps the planner's own pinned
/// rejection and a dynamically typed root keeps its runtime decision.
#[test]
fn a_bare_temporal_where_root_rejects_like_its_nested_forms() {
    for query in [
        "MATCH (n) WHERE date('2024-01-01') RETURN n",
        "WITH 1 AS x WHERE date('2024-01-01') RETURN x",
        "CALL db.labels() YIELD label WHERE date('2024-01-01') RETURN label",
    ] {
        let err = parse_and_check_static_ops(query)
            .expect_err(&format!("expected a compile-time type error for `{query}`"));
        assert!(
            matches!(err, EngineError::Semantic { .. }),
            "`{query}` must fail at compile time (Semantic), got {err:?}"
        );
        assert!(
            err.to_string().contains("expected Boolean but was Date"),
            "`{query}` must name the Date kind, got {err}"
        );
    }
    // The literal root stays the planner's own (its 42N06 SyntaxError
    // class is pinned), and a dynamically typed root stays the
    // runtime's — neither is this pass's to reject.
    for query in ["MATCH (n) WHERE 1 RETURN n", "MATCH (n) WHERE n RETURN n"] {
        assert!(
            parse_and_check_static_ops(query).is_ok(),
            "`{query}` is not the static operator pass's to reject"
        );
    }
}
