//! Integration and differential tests for length-only path rewriting and
//! streaming `WITH` projection before unlimited `ORDER BY`.

use std::sync::Arc;

use crate::common;
use common::plan::plan;
use relate::{PlanNode, Value};

fn text(s: &str) -> Value {
    Value::String(Arc::from(s))
}

fn seed_chain(conn: &mut relate::Connection, len: i64) {
    common::run(
        conn,
        &format!("UNWIND range(1, {len}) AS i CREATE (:N {{id: i}})"),
    );
    common::run(
        conn,
        &format!(
            "UNWIND range(1, {}) AS i \
             MATCH (a:N {{id: i}}), (b:N {{id: i + 1}}) \
             CREATE (a)-[:E]->(b)",
            len - 1
        ),
    );
}

#[test]
fn fixed_length_path_returns_exact_counts_and_column_names() {
    let mut conn = common::connection();
    seed_chain(&mut conn, 4);

    let res = common::run(
        &mut conn,
        "MATCH p = (a:N)-[:E]->(b:N)-[:E]->(c:N) \
         RETURN a.id, c.id, length(p), size(relationships(p)), size(nodes(p)) \
         ORDER BY a.id",
    );
    assert_eq!(
        res.header.columns,
        [
            "a.id",
            "c.id",
            "length(p)",
            "size(relationships(p))",
            "size(nodes(p))"
        ]
    );
    assert_eq!(
        res.rows,
        vec![
            vec![
                Value::Int(1),
                Value::Int(3),
                Value::Int(2),
                Value::Int(2),
                Value::Int(3),
            ],
            vec![
                Value::Int(2),
                Value::Int(4),
                Value::Int(2),
                Value::Int(2),
                Value::Int(3),
            ],
        ]
    );
}

#[test]
fn var_length_path_matches_materialized_reference_including_zero_hops() {
    let mut conn = common::connection();
    seed_chain(&mut conn, 6);

    let rewritten = common::run(
        &mut conn,
        "MATCH p = (a:N {id: 1})-[:E*0..4]->(b:N) \
         RETURN b.id, length(p), size(relationships(p)), size(nodes(p)) \
         ORDER BY length(p), b.id",
    );
    assert_eq!(
        rewritten.header.columns,
        [
            "b.id",
            "length(p)",
            "size(relationships(p))",
            "size(nodes(p))"
        ]
    );
    // Reference query forces path materialization via `p IS NOT NULL`.
    let reference = common::run(
        &mut conn,
        "MATCH p = (a:N {id: 1})-[:E*0..4]->(b:N) \
         WHERE p IS NOT NULL \
         RETURN b.id, length(p), size(relationships(p)), size(nodes(p)) \
         ORDER BY length(p), b.id",
    );
    assert_eq!(rewritten.rows, reference.rows);
    assert_eq!(rewritten.rows.len(), 5);
    assert_eq!(
        rewritten.rows[0],
        vec![Value::Int(1), Value::Int(0), Value::Int(0), Value::Int(1)]
    );
    assert_eq!(
        rewritten.rows[4],
        vec![Value::Int(5), Value::Int(4), Value::Int(4), Value::Int(5)]
    );
}

#[test]
fn optional_match_fixed_and_varlen_propagate_null_on_miss() {
    let mut conn = common::connection();
    seed_chain(&mut conn, 3);
    // Isolated node with no outgoing :E edge.
    common::run(&mut conn, "CREATE (:N {id: 99})");

    let fixed = common::run(
        &mut conn,
        "MATCH (a:N) WHERE a.id IN [1, 99] \
         OPTIONAL MATCH p = (a)-[:E]->(b:N) \
         RETURN a.id, length(p), size(relationships(p)), size(nodes(p)) \
         ORDER BY a.id",
    );
    assert_eq!(
        fixed.rows,
        vec![
            vec![Value::Int(1), Value::Int(1), Value::Int(1), Value::Int(2)],
            vec![Value::Int(99), Value::Null, Value::Null, Value::Null],
        ]
    );

    let varlen = common::run(
        &mut conn,
        "MATCH (a:N) WHERE a.id IN [1, 99] \
         OPTIONAL MATCH p = (a)-[:E*1..2]->(b:N) \
         RETURN a.id, b.id, length(p), size(relationships(p)), size(nodes(p)) \
         ORDER BY a.id, length(p)",
    );
    assert_eq!(
        varlen.rows,
        vec![
            vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(1),
                Value::Int(1),
                Value::Int(2),
            ],
            vec![
                Value::Int(1),
                Value::Int(3),
                Value::Int(2),
                Value::Int(2),
                Value::Int(3),
            ],
            vec![
                Value::Int(99),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
            ],
        ]
    );
}

#[test]
fn with_unlimited_order_by_handles_projected_and_unprojected_sort_keys() {
    let mut conn = common::connection();
    common::run(
        &mut conn,
        "CREATE (:P {name: 'carol', age: 30}), \
                (:P {name: 'alice', age: 40}), \
                (:P {name: 'bob', age: 20})",
    );

    // Order keys reference only projected aliases.
    let by_alias = common::rows(
        &mut conn,
        "MATCH (a:P) WITH a.name AS n, a.age AS age ORDER BY n, age RETURN n, age",
    );
    assert_eq!(
        by_alias,
        vec![
            vec![text("alice"), Value::Int(40)],
            vec![text("bob"), Value::Int(20)],
            vec![text("carol"), Value::Int(30)],
        ]
    );

    // Order key references non-projected pre-WITH variable `a.age`.
    let by_unprojected = common::rows(
        &mut conn,
        "MATCH (a:P) WITH a.name AS n ORDER BY a.age RETURN n",
    );
    assert_eq!(
        by_unprojected,
        vec![vec![text("bob")], vec![text("carol")], vec![text("alice")],]
    );
}

#[test]
fn unwind_with_unlimited_order_by_drops_dead_columns_before_buffering() {
    // Each generated row carries a 512-element list `big` (~12 KiB), which is
    // dropped by `WITH k AS id ORDER BY id DESC`. Under a 16 MiB workspace
    // budget, holding all 10_000 raw rows before projection would exceed the
    // budget, whereas streaming the projection before buffering into ORDER BY
    // holds only 10_000 integers and succeeds comfortably.
    let mut conn = common::workspace_capped(16 << 20);
    let rows = common::rows(
        &mut conn,
        "UNWIND range(1, 10000) AS i \
         WITH i, range(1, 512) AS big \
         UNWIND [i] AS k \
         WITH k AS id ORDER BY id DESC \
         RETURN count(*) AS c, min(id) AS lo, max(id) AS hi",
    );
    assert_eq!(
        rows,
        vec![vec![Value::Int(10_000), Value::Int(1), Value::Int(10_000)]]
    );
}

fn collect_operators(node: &PlanNode, out: &mut Vec<String>) {
    out.push(node.operator.clone());
    for child in &node.children {
        collect_operators(child, out);
    }
}

#[test]
fn profile_fixed_length_named_path_matches_unnamed_operator_shape() {
    let mut conn = common::connection();
    common::run(
        &mut conn,
        "UNWIND range(1, 20) AS i \
         CREATE (a:A {id: i})-[:R]->(b:B {id: i})",
    );

    let unnamed = common::run(
        &mut conn,
        "PROFILE MATCH (a:A)-[:R]->(b:B) RETURN count(*) AS c, min(1) AS m",
    );
    let named = common::run(
        &mut conn,
        "PROFILE MATCH p = (a:A)-[:R]->(b:B) RETURN count(*) AS c, min(length(p)) AS m",
    );
    assert_eq!(named.rows, unnamed.rows);

    let mut unnamed_ops = Vec::new();
    collect_operators(plan(&unnamed), &mut unnamed_ops);
    let mut named_ops = Vec::new();
    collect_operators(plan(&named), &mut named_ops);
    assert_eq!(
        named_ops, unnamed_ops,
        "length-only fixed-length path should land on the same operator plan as the unnamed query"
    );
}

#[test]
fn aoc_chain_query_exact_answer_and_bounded_memory() {
    let mut conn = common::workspace_capped(16 << 20);
    seed_chain(&mut conn, 50);

    let count_rows = common::rows(
        &mut conn,
        "UNWIND range(1, 50) AS x \
         MATCH p = (a:N {id: x})-[:E*1..10]->(b:N) \
         WITH a.id AS aid, b.id AS bid, length(p) AS len \
         ORDER BY aid, bid, len \
         RETURN count(*)",
    );
    // For x in 1..=40: 10 hops each (400); for x in 41..=50: 9+8+...+0 = 45.
    assert_eq!(count_rows, vec![vec![Value::Int(445)]]);

    // Differential check against a reference query that materializes `p`.
    let actual = common::rows(
        &mut conn,
        "UNWIND range(1, 15) AS x \
         MATCH p = (a:N {id: x})-[:E*1..10]->(b:N) \
         WITH a.id AS aid, b.id AS bid, length(p) AS len \
         ORDER BY aid, bid, len \
         RETURN aid, bid, len",
    );
    let expected = common::rows(
        &mut conn,
        "UNWIND range(1, 15) AS x \
         MATCH p = (a:N {id: x})-[:E*1..10]->(b:N) \
         WHERE p IS NOT NULL \
         WITH a.id AS aid, b.id AS bid, length(p) AS len \
         ORDER BY aid, bid, len \
         RETURN aid, bid, len",
    );
    assert_eq!(actual, expected);
}

#[test]
fn collect_subquery_map_projection_shorthand_preserves_path() {
    let mut conn = common::connection();
    seed_chain(&mut conn, 2);

    let rows = common::rows(
        &mut conn,
        "MATCH p = (a:N)-[:E]->(b:N) \
         RETURN length(p) AS len, COLLECT { RETURN a { p } } AS maps",
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], Value::Int(1));
    assert!(
        matches!(&rows[0][1], Value::List(items) if items.len() == 1),
        "expected one map entry carrying p, got {:?}",
        rows[0][1]
    );
}

#[test]
fn zero_hop_named_path_match_and_optional_miss() {
    let mut conn = common::connection();
    common::run(&mut conn, "CREATE (:N {id: 1})");

    let hit = common::rows(
        &mut conn,
        "MATCH p = (a:N) RETURN a.id, length(p), size(nodes(p))",
    );
    assert_eq!(hit, vec![vec![Value::Int(1), Value::Int(0), Value::Int(1)]]);

    let miss = common::rows(
        &mut conn,
        "OPTIONAL MATCH p = (a:Missing) RETURN length(p), size(nodes(p))",
    );
    assert_eq!(miss, vec![vec![Value::Null, Value::Null]]);
}

#[test]
fn multi_hop_pivot_plus_varlen_reports_total_hops() {
    let mut conn = common::connection();
    seed_chain(&mut conn, 6);
    // Index on :N(id) encourages pivoting on `b:N {id: 2}` (index 1 > 0)
    // before walking the trailing var-length hop.
    common::run(&mut conn, "CREATE INDEX n_id FOR (n:N) ON (n.id)");

    let actual = common::rows(
        &mut conn,
        "MATCH p = (a:N)-[:E]->(b:N {id: 2})-[:E*1..3]->(c:N) \
         RETURN a.id, b.id, c.id, length(p), size(nodes(p)) \
         ORDER BY length(p)",
    );
    let expected = common::rows(
        &mut conn,
        "MATCH p = (a:N)-[:E]->(b:N {id: 2})-[:E*1..3]->(c:N) \
         WHERE p IS NOT NULL \
         RETURN a.id, b.id, c.id, length(p), size(nodes(p)) \
         ORDER BY length(p)",
    );
    assert_eq!(actual, expected);
    assert_eq!(
        actual,
        vec![
            vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(3),
                Value::Int(2),
                Value::Int(3),
            ],
            vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(4),
                Value::Int(3),
                Value::Int(4),
            ],
            vec![
                Value::Int(1),
                Value::Int(2),
                Value::Int(5),
                Value::Int(4),
                Value::Int(5),
            ],
        ]
    );
}

#[test]
fn unwind_with_distinct_unlimited_order_by_streams_and_deduplicates() {
    let mut conn = common::connection();
    let rows = common::rows(
        &mut conn,
        "UNWIND [3, 1, 2, 1, 3, 2] AS x \
         WITH DISTINCT x AS v ORDER BY v DESC \
         RETURN v",
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(3)],
            vec![Value::Int(2)],
            vec![Value::Int(1)]
        ]
    );
}
