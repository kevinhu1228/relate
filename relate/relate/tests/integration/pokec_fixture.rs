//! The synthetic pokec fixture as the integration suites use it: open
//! `SMALL` (the traverse-bench small counts) through `relate-test-support`,
//! then run three representative benchmark queries against it — a point
//! read through the `user_id` index, a multi-hop `DISTINCT` expansion,
//! and the age-index-driven 2-hop filter class. This is the fixture's
//! consumer contract: if the fixture's shape drifts away from what these
//! query classes need, this test says so.

use crate::common;

use common::rows::count;
use relate_test_support::pokec::{self, PokecShape};

#[test]
fn the_small_fixture_serves_the_benchmark_query_classes() {
    let db = pokec::open(PokecShape::SMALL).unwrap();
    let mut conn = db.connect().unwrap();

    // single_vertex_read: one point through the index, one row.
    assert_eq!(
        count(&mut conn, "MATCH (n:User {id: 5000}) RETURN count(n)"),
        1
    );

    // expansion_2's class: distinct 2-hop neighbours of a mid-degree
    // node — non-empty, and no more than the node count.
    let two_hop = count(
        &mut conn,
        "MATCH (s:User {id: 5000})-->()-->(n:User) RETURN count(DISTINCT n)",
    );
    assert!(two_hop > 0, "the 2-hop class answered nothing");
    assert!(
        two_hop <= PokecShape::SMALL.nodes as i64,
        "the 2-hop class exceeded the node count: {two_hop}"
    );

    // scan_expand_2hop_filter's class: the age index drives the answer,
    // and it is a small one like the real data's.
    let over_50 = count(&mut conn, "MATCH (n:User) WHERE n.age > 50 RETURN count(n)");
    assert!(
        over_50 > 0,
        "the age > 50 class is empty — the skew erased it"
    );
    assert!(over_50 <= 100, "the age > 50 class is not small: {over_50}");

    // Both relationship endpoints are `:User` — the schema invariant the
    // fixture promises, checked with the endpoint types the pattern
    // names rather than an untyped `()`.
    assert_eq!(
        count(
            &mut conn,
            "MATCH (a:User)-[e:Friend]->(b:User) RETURN count(e)"
        ),
        PokecShape::SMALL.rels as i64
    );
}

/// The string-read group shapes (`str_eq_count`, `str_group_by`,
/// `two_hop_distinct` of the pokec latency catalogue): `PROFILE` proves the
/// base query and its syntactic perturbations (inline map vs clause `WHERE`
/// vs node-level `WHERE`, `$param` vs literal, mirrored operands, reversed
/// direction) land on one plan shape, none declining to the walker.
#[test]
fn the_string_read_group_shapes_keep_one_plan_across_perturbations() {
    use common::plan::{assert_same_shape, plan, served};
    use common::rows::run_with_params;
    use common::values::{int, params, string};

    let db = pokec::open(PokecShape::SMALL).unwrap();
    let mut conn = db.connect().unwrap();
    let p = params(&[("g", string("man")), ("id", int(5000))]);

    let counted =
        |conn: &mut relate::Connection, query: &str| match run_with_params(conn, query, p.clone())
            .rows
            .as_slice()
        {
            [row] => match row.as_slice() {
                [relate::Value::Int(n)] => *n,
                other => panic!("{query}: expected one count, got {other:?}"),
            },
            other => panic!("{query}: expected one row, got {other:?}"),
        };
    let profiled = |conn: &mut relate::Connection, query: &str| {
        let result = run_with_params(conn, &format!("PROFILE {query}"), p.clone());
        assert!(
            served(plan(&result)).is_none(),
            "{query}: must not decline to the walker: {:?}",
            plan(&result)
        );
        result
    };

    let equality = [
        "MATCH (n:User {gender: 'man'}) RETURN count(n)",
        "MATCH (n:User) WHERE n.gender = 'man' RETURN count(n)",
        "MATCH (n:User WHERE n.gender = 'man') RETURN count(n)",
        "MATCH (n:User) WHERE 'man' = n.gender RETURN count(n)",
        "MATCH (n:User) WHERE n.gender = $g RETURN count(n)",
    ];
    let want = counted(&mut conn, equality[0]);
    assert!(want > 0);
    let results: Vec<_> = equality.iter().map(|q| profiled(&mut conn, q)).collect();
    for (q, result) in equality.iter().zip(&results) {
        assert_eq!(counted(&mut conn, q), want, "{q}");
        assert_same_shape(plan(&results[0]), plan(result));
    }

    let group_by = [
        "MATCH (n:User) WITH n.gender AS g, count(*) AS c RETURN sum(c)",
        "MATCH (n:User) WITH n.gender AS gender, count(*) AS n RETURN sum(n)",
    ];
    let results: Vec<_> = group_by.iter().map(|q| profiled(&mut conn, q)).collect();
    assert_same_shape(plan(&results[0]), plan(&results[1]));

    let two_hop = [
        "MATCH (a:User {id: 5000})-[:Friend]->()-[:Friend]->(b:User) RETURN count(DISTINCT b)",
        "MATCH (a:User)-[:Friend]->()-[:Friend]->(b:User) WHERE a.id = 5000 RETURN count(DISTINCT b)",
        "MATCH (a:User {id: $id})-[:Friend]->()-[:Friend]->(b:User) RETURN count(DISTINCT b)",
        "MATCH (b:User)<-[:Friend]-()<-[:Friend]-(a:User {id: 5000}) RETURN count(DISTINCT b)",
    ];
    let want = counted(&mut conn, two_hop[0]);
    let results: Vec<_> = two_hop.iter().map(|q| profiled(&mut conn, q)).collect();
    for (q, result) in two_hop.iter().zip(&results) {
        assert_eq!(counted(&mut conn, q), want, "{q}");
        assert_same_shape(plan(&results[0]), plan(result));
    }
}
