//! The column source's serving gate (ADR-0734 point 6): the source answers
//! only for ids unchanged since attach, and each columnar path — the batched
//! point read, the scan column, the zone groups and the aggregate fold —
//! serves an id a commit wrote or deleted from the compact or live tier.
//! Every test runs a store-on population beside the same store-off
//! population and holds their answers equal.

use std::sync::Arc;

use relate_core::Value;

use crate::exec::test_support::{
    exec_autocommit, exec_write_uncommitted, profiled, same_rows, served, try_exec_cypher,
};
use crate::graph::Graph;

use super::tests::{chain_graph, clustered, source_from_graph_keys};
use super::ColumnSource;

/// A store-on population: `create` run, then a column source over `keys`
/// attached at the graph's commit timestamp.
fn store_on(create: &str, keys: &[&str]) -> (Graph, Arc<ColumnSource>) {
    let g = Graph::default();
    exec_autocommit(&g, create).unwrap();
    let source = source_from_graph_keys(&g, keys, 2, 2);
    assert!(g.attach_column_source(Arc::clone(&source)));
    (g, source)
}

/// The store-off twin: `create` run with no column source attached.
fn store_off(create: &str) -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, create).unwrap();
    g
}

const CREATE: &str = "CREATE (:T {k: 1}), (:T {k: 2}), (:T {k: 3}), (:T {k: 4})";

/// After a committed write of a new value, the batched point read and the
/// scan column return the new value, a `WHERE` on it returns the row, and
/// count, min, max and sum equal the store-off results.
#[test]
fn serving_gate_committed_write_returns_the_row_new_value_and_store_off_aggregates() {
    let (on, _source) = store_on(CREATE, &["k"]);
    let off = store_off(CREATE);
    for g in [&on, &off] {
        exec_autocommit(g, "MATCH (n:T) WHERE n.k = 4 SET n.k = 99").unwrap();
    }

    let new_value = "MATCH (n:T) WHERE n.k = 99 RETURN n.k";
    let on_rows = try_exec_cypher(&on, new_value).unwrap();
    assert!(
        same_rows(&on_rows, &try_exec_cypher(&off, new_value).unwrap()),
        "the WHERE on the new value answers the store-off row"
    );
    assert_eq!(
        on_rows.rows,
        vec![vec![Value::Int(99)]],
        "the row's new value is served, never the base column's"
    );

    let old_value = "MATCH (n:T) WHERE n.k = 4 RETURN count(*) AS c";
    assert!(
        same_rows(
            &try_exec_cypher(&on, old_value).unwrap(),
            &try_exec_cypher(&off, old_value).unwrap()
        ),
        "the base value no longer answers after the write"
    );

    let aggregates = "MATCH (n:T) RETURN count(*) AS c, count(n.k) AS ck, \
                      min(n.k) AS mi, max(n.k) AS ma, sum(n.k) AS s";
    assert!(
        same_rows(
            &try_exec_cypher(&on, aggregates).unwrap(),
            &try_exec_cypher(&off, aggregates).unwrap()
        ),
        "count, min, max and sum equal the store-off results"
    );
}

/// A committed delete drops the row: the `WHERE` finds nothing and the
/// aggregates equal the store-off results.
#[test]
fn serving_gate_committed_delete_matches_store_off() {
    let (on, _source) = store_on(CREATE, &["k"]);
    let off = store_off(CREATE);
    for g in [&on, &off] {
        exec_autocommit(g, "MATCH (n:T) WHERE n.k = 3 DELETE n").unwrap();
    }

    let gone = "MATCH (n:T) WHERE n.k = 3 RETURN n.k";
    let on_rows = try_exec_cypher(&on, gone).unwrap();
    assert!(on_rows.rows.is_empty(), "the deleted row is gone");
    assert!(same_rows(&on_rows, &try_exec_cypher(&off, gone).unwrap()));

    let aggregates =
        "MATCH (n:T) RETURN count(*) AS c, min(n.k) AS mi, max(n.k) AS ma, sum(n.k) AS s";
    assert!(
        same_rows(
            &try_exec_cypher(&on, aggregates).unwrap(),
            &try_exec_cypher(&off, aggregates).unwrap()
        ),
        "the aggregates equal the store-off results after the delete"
    );
}

/// An aborted write never reaches the commit feed: the base answers are
/// unchanged, whether the statement's scratch is dropped uncommitted or a
/// write window aborts after marking a row.
#[test]
fn serving_gate_abort_leaves_base_answers_unchanged() {
    let (g, _source) = store_on(CREATE, &["k"]);
    let query = "MATCH (n:T) WHERE n.k = 3 RETURN n.k";
    let before = try_exec_cypher(&g, query).unwrap();

    // An uncommitted statement's scratch is dropped: the graph is untouched.
    exec_write_uncommitted(&g, "MATCH (n:T) WHERE n.k = 3 SET n.k = 77");
    assert!(
        same_rows(&try_exec_cypher(&g, query).unwrap(), &before),
        "an uncommitted write leaves the base answers unchanged"
    );

    // A write window that marks a row and aborts clears the pending feed
    // without ever dirtying the source.
    let target = g.all_node_ids_at(g.commit_ts())[2];
    g.begin_write().unwrap();
    g.set_property_node(target, "k", Value::Int(88)).unwrap();
    g.abort_write().unwrap();
    assert!(
        same_rows(&try_exec_cypher(&g, query).unwrap(), &before),
        "an aborted write leaves the base answers unchanged"
    );
}

/// A committed write moves a value out of its row group's stale bounds: the
/// group holding it is never zone-skipped, so the post-write match survives
/// while the untouched groups still prune.
#[test]
fn serving_gate_zone_pruning_after_a_write_never_drops_a_post_write_match() {
    let k = clustered(200);
    let on = chain_graph(&k);
    assert!(on.attach_column_source(source_from_graph_keys(&on, &["k", "j"], 2, 4)));
    let off = chain_graph(&k);
    let write = "MATCH (b:S {id: 199}) SET b.k = -1";
    for g in [&on, &off] {
        exec_autocommit(g, write).unwrap();
    }

    let query = "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) \
                 WHERE b.k < 20 RETURN b.k LIMIT 100000";
    let on_rows = try_exec_cypher(&on, query).unwrap();
    assert!(
        same_rows(&on_rows, &try_exec_cypher(&off, query).unwrap()),
        "the zone-pruned filter answers the store-off result after a committed write"
    );
    assert!(
        on_rows.rows.contains(&vec![Value::Int(-1)]),
        "the post-write match survives zone pruning"
    );
    assert!(
        served(&profiled(&on, query)).batch.zone_skips > 0,
        "the untouched groups still prune"
    );
}
