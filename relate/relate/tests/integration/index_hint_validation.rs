//! Index-hint fulfillability end to end: the hints Neo4j refuses at compile
//! time — a `USING TEXT INDEX` hint compared against a value known not to be
//! a string, and a hint whose property occurs only under `XOR` — fail with
//! the unfulfillable-hint error, while the hinted queries Neo4j serves keep
//! their answers and their plans (live Neo4j 2026.11).

use crate::common;

use common::plan::{find_node, find_nodes_where, plan};
use common::{
    assert_ce_rejection, connection, int, params, run, run_with_params, scalar_one, string,
};

fn hinted_store() -> relate::Connection {
    let mut conn = connection();
    for statement in [
        "CREATE (:Person {name: 'Alice', age: 30}), (:Person {name: 'Bob', age: 40}), \
         (:Movie {title: 'Heat'}), (:Movie {title: 'Alien'}), (:Genre {title: 'Heat'})",
        "CREATE RANGE INDEX FOR (n:Person) ON (n.age)",
        "CREATE TEXT INDEX FOR (n:Person) ON (n.name)",
        "CREATE TEXT INDEX FOR (n:Movie) ON (n.title)",
    ] {
        run(&mut conn, statement);
    }
    conn
}

/// A TEXT hint compared against a non-string, a TEXT hint over an `IN` list
/// holding a non-string, a plain hint whose property occurs only under
/// `XOR`, and a plain hint on a label disjunction are each refused, naming
/// the hint as written. Each statement runs twice — the second run takes
/// the plan cache's template path — and the integer statement is followed by
/// another integer sharing its template.
#[test]
fn unservable_hints_are_refused() {
    let mut conn = hinted_store();
    for (statement, hint) in [
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(age)",
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = 40 \
             RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(age)",
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', null] RETURN count(*) AS c",
            "USING TEXT INDEX n:Person(name)",
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE (false XOR n.title = 'Heat') RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
        (
            "MATCH (n:Movie|Genre) USING INDEX n:Movie(title) WHERE n.title = 'Heat' \
             RETURN count(*) AS c",
            "USING INDEX n:Movie(title)",
        ),
    ] {
        for _ in 0..2 {
            assert_ce_rejection(
                &mut conn,
                statement,
                &format!("the hint(s) {hint} cannot be fulfilled"),
                "SyntaxError",
            );
        }
    }
}

/// The servable neighbours keep their answers: a TEXT hint against a string
/// (literal or parameter), a plain hint reached through `OR` or `NOT`, and
/// a plain hint served by `IS NOT NULL` alone.
#[test]
fn servable_hints_keep_their_answers() {
    let mut conn = hinted_store();
    for (statement, expected) in [
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' \
             RETURN count(*) AS c",
            1,
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(age) WHERE n.age = '30' \
             RETURN count(*) AS c",
            0,
        ),
        (
            "MATCH (n:Person) USING TEXT INDEX n:Person(name) \
             WHERE n.name IN ['Alice', 'Bob'] RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN count(*) AS c",
            2,
        ),
        (
            "MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') \
             RETURN count(*) AS c",
            1,
        ),
        (
            "MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age IS NOT NULL \
             RETURN count(*) AS c",
            2,
        ),
    ] {
        assert_eq!(
            scalar_one(&mut conn, statement),
            int(expected),
            "{statement}"
        );
    }
    let parameterized = run_with_params(
        &mut conn,
        "MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = $name \
         RETURN count(*) AS c",
        params(&[("name", string("Bob"))]),
    );
    assert_eq!(parameterized.rows, vec![vec![int(1)]]);
}

/// The operator names of a PROFILE plan, pre-order.
fn operator_names(profiled: &relate::QueryResult) -> Vec<String> {
    find_nodes_where(plan(profiled), |_| true)
        .into_iter()
        .map(|node| node.operator.clone())
        .collect()
}

/// The hint is validation only: a servable hinted query plans exactly the
/// operators its unhinted twin plans, across the syntactic perturbations
/// (hint spelling, mirrored comparison, parentheses, `$param` vs literal,
/// `OR`/`NOT` wrapping) — the range-index equality on the index seek, the
/// text-index shapes on the plan the unhinted query takes.
#[test]
fn a_servable_hint_keeps_the_unhinted_plan() {
    let mut conn = hinted_store();
    let range_seek = "PROFILE MATCH (n:Person) WHERE n.age = 30 RETURN count(*) AS c";
    let profiled = run(&mut conn, range_seek);
    assert!(
        find_node(plan(&profiled), "NodeIndexSeek").is_some(),
        "the range equality seeks: {:?}",
        plan(&profiled)
    );
    for (unhinted, hinted) in [
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING RANGE INDEX n:Person(age) WHERE n.age = 30 \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE 30 = n.age \
             RETURN count(*) AS c",
        ),
        (
            range_seek,
            "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE (n.age = 30) \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE n.name = 'Alice' RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name = 'Alice' \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE 'Alice' = n.name RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE 'Alice' = n.name \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Person) WHERE n.name CONTAINS 'li' RETURN count(*) AS c",
            "PROFILE MATCH (n:Person) USING TEXT INDEX n:Person(name) WHERE n.name CONTAINS 'li' \
             RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Movie) WHERE n.title = 'Heat' OR n.title = 'Alien' \
             RETURN count(*) AS c",
            "PROFILE MATCH (n:Movie) USING INDEX n:Movie(title) \
             WHERE n.title = 'Heat' OR n.title = 'Alien' RETURN count(*) AS c",
        ),
        (
            "PROFILE MATCH (n:Movie) WHERE NOT (n.title = 'Heat') RETURN count(*) AS c",
            "PROFILE MATCH (n:Movie) USING INDEX n:Movie(title) WHERE NOT (n.title = 'Heat') \
             RETURN count(*) AS c",
        ),
    ] {
        assert_eq!(
            operator_names(&run(&mut conn, hinted)),
            operator_names(&run(&mut conn, unhinted)),
            "{hinted}"
        );
    }
    let age = || params(&[("age", int(30))]);
    let unhinted = run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Person) WHERE n.age = $age RETURN count(*) AS c",
        age(),
    );
    let hinted = run_with_params(
        &mut conn,
        "PROFILE MATCH (n:Person) USING INDEX n:Person(age) WHERE n.age = $age \
         RETURN count(*) AS c",
        age(),
    );
    assert_eq!(operator_names(&hinted), operator_names(&unhinted));
    assert_eq!(operator_names(&hinted), operator_names(&profiled));
}
