//! `AND`/`OR` evaluate left to right and stop once the left operand decides
//! the result, so a guard on the left protects the right operand (the
//! AoC-2026 report item 1.3; Neo4j returns `false` for the first query).

use crate::common;

use std::collections::BTreeMap;

use relate::{ArithmeticFailure, Error, Value};

use common::{assert_error_class, connection, refused_literal, rows, run_with_params, scalar_one};

fn one(query: &str) -> Value {
    scalar_one(&mut connection(), query)
}

#[test]
fn a_false_left_operand_protects_the_right_of_and() {
    assert_eq!(
        one("WITH 0 AS x RETURN x = 1 AND 1/x > 0 AS r"),
        Value::Bool(false)
    );
}

#[test]
fn a_true_left_operand_protects_the_right_of_or() {
    assert_eq!(
        one("WITH 0 AS x RETURN x = 0 OR 1/x > 0 AS r"),
        Value::Bool(true)
    );
}

#[test]
fn a_guard_protects_a_row_filter_and_an_index_bound() {
    assert_eq!(
        rows(
            &mut connection(),
            "UNWIND [0, 2, 4] AS x WITH x WHERE x <> 0 AND 8 % x = 0 RETURN x ORDER BY x"
        ),
        vec![vec![Value::Int(2)], vec![Value::Int(4)]]
    );
    assert_eq!(
        one("WITH [1, 2] AS l RETURN 5 < size(l) AND l[5] = 1 AS r"),
        Value::Bool(false)
    );
}

#[test]
fn an_undecided_left_still_evaluates_the_right() {
    // null AND false is false, null OR true is true: the right decides.
    assert_eq!(one("RETURN null AND false AS r"), Value::Bool(false));
    assert_eq!(one("RETURN null OR true AS r"), Value::Bool(true));
    assert_eq!(one("RETURN null AND true AS r"), Value::Null);
    // true AND <error> and false OR <error> still raise.
    assert_eq!(
        refused_literal(
            &mut connection(),
            "WITH 0 AS x RETURN x = 0 AND 1/x > 0 AS r"
        ),
        Error::arithmetic(ArithmeticFailure::DivisionByZero)
    );
}

#[test]
fn a_non_boolean_left_operand_is_still_a_type_error() {
    let query = "UNWIND [1] AS x RETURN x AND true AS r";
    let error = refused_literal(&mut connection(), query);
    assert_error_class(&error, "TypeError", query);
}

#[test]
fn a_decided_left_operand_also_protects_the_right_inside_an_aggregation() {
    // `count(*) > 5` is false: the right side's `1 / $z` never runs, as in
    // the scalar evaluator.
    let z = || BTreeMap::from([("z".to_string(), Value::Int(0))]);
    for (query, want) in [
        (
            "UNWIND [1] AS x RETURN count(*) > 5 AND 1 / $z > 0 AS r",
            false,
        ),
        (
            "UNWIND [1] AS x RETURN count(*) > 0 OR 1 / $z > 0 AS r",
            true,
        ),
    ] {
        let rows = run_with_params(&mut connection(), query, z()).rows;
        assert_eq!(rows, vec![vec![Value::Bool(want)]], "{query}");
    }
}

#[test]
fn a_long_and_or_chain_over_aggregates_stays_linear() {
    // Twenty undecided left operands: re-evaluating each left operand
    // twice would make this 2^20 evaluations.
    let chain = (0..20).fold(String::from("count(*) > 0"), |acc, _| {
        format!("({acc} AND count(*) > 0)")
    });
    assert_eq!(
        one(&format!("UNWIND [1] AS x RETURN {chain} AS r")),
        Value::Bool(true)
    );
}
