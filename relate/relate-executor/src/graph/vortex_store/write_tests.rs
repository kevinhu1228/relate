//! ADR-0734 point 8 for the mutation and overlay readers, store-on versus
//! store-off: a store-on restore leaves a part's promoted keys to the column
//! source, so a write's copy-on-write must copy the base row's full promoted
//! row into the live tier before the edit, the overlay must resolve a row
//! from the live tier then the base tier, and an abort must leave the base
//! unchanged. Each test runs the same edits on a store-off graph (the compact
//! records hold every key) and a store-on graph (the compact records hold the
//! residual keys, the attached source the promoted ones); every answer must
//! agree, and an older snapshot must still see the base row.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{NodeId, Value};

use crate::exec::test_support::{exec_cypher, write_scratch};
use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::test_table::{ints, store_off as off_fixture, store_on as on_fixture, strings};

/// The promoted keys the store-on compact records drop.
const PROMOTED: [&str; 2] = ["k", "name"];

/// One population row's properties: a residual `other`, a low-cardinality
/// promoted `k`, and a promoted string `name`.
fn props(i: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("other".to_string(), Value::Int(i * 7)),
        ("k".to_string(), Value::Int(i % 16)),
        (
            "name".to_string(),
            Value::String(format!("n{}", i % 7).into()),
        ),
    ])
}

/// The store-off arm of this population, its indexes built for the readers.
fn store_off(rows: i64) -> Graph {
    let graph = off_fixture(rows, props);
    graph.rebuild_indexes().unwrap();
    graph
}

/// The store-on arm: the same rows restored, the compact records holding the
/// residual `other` alone, and the attached source carrying `k` and `name`.
fn store_on(rows: i64, group_rows: usize) -> Graph {
    let k: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    let name: Vec<Option<String>> = (0..rows).map(|i| Some(format!("n{}", i % 7))).collect();
    let graph = on_fixture(
        rows,
        group_rows,
        props,
        vec![("k", ints(k)), ("name", strings(name))],
        true,
    );
    graph.rebuild_indexes().unwrap();
    graph
}

/// Both arms of one test, each with its own row count and group size.
fn both(rows: i64) -> [Graph; 2] {
    [store_off(rows), store_on(rows, 2)]
}

fn promoted(g: &Graph, id: NodeId, ts: u64) -> (Value, Value) {
    let k = g
        .node_prop_at(id, ts, "k")
        .expect("a promoted int")
        .expect("present");
    let name = g
        .node_prop_at(id, ts, "name")
        .expect("a promoted string")
        .expect("present");
    (k, name)
}

/// A write on a different key copies the base row's full promoted row into
/// the live tier before the edit: the promoted values survive the copy, and
/// the written record shadows the base row for every key.
#[test]
fn reader_write_set_copies_the_promoted_row_store_on_and_store_off() {
    for graph in both(4) {
        let base = graph.commit_ts();
        let id = 1;
        let (k, name) = promoted(&graph, id, base);
        graph.begin_write().unwrap();
        graph
            .set_property_node(id, "other", Value::Int(999))
            .unwrap();
        graph.commit_write();
        let ts = graph.commit_ts();
        assert!(ts > base, "the write installed a newer version");
        assert_eq!(promoted(&graph, id, ts), (k.clone(), name.clone()));
        let node = graph.node_at(id, ts).unwrap().expect("a visible node");
        assert_eq!(node.properties.get("other"), Some(&Value::Int(999)));
        assert_eq!(node.properties.get("k"), Some(&k));
        assert_eq!(node.properties.get("name"), Some(&name));
        let keys = graph.node_prop_keys_at(id, ts).unwrap();
        for key in PROMOTED.into_iter().chain(["other"]) {
            assert!(
                keys.iter().any(|present| present == key),
                "key set omits {key}"
            );
        }
        if graph.has_column_source() {
            // The commit's publication feeds the source's serving gate: the
            // written row is the live tier's, never the source's.
            assert!(
                !graph.columnar_serves_batch(ts, &[id]),
                "the source stops answering the written row"
            );
            assert!(
                graph.columnar_serves_batch(ts, &[0]),
                "an untouched row stays the source's"
            );
        }
    }
}

/// `SET n.k = null` removes a value that is really there: the copy-on-write
/// copied the promoted row first, so the source's base row must not
/// resurrect the key through the restored record's absence.
#[test]
fn reader_write_remove_drops_a_promoted_key_store_on_and_store_off() {
    for graph in both(4) {
        let base = graph.commit_ts();
        let id = 2;
        let (k, _) = promoted(&graph, id, base);
        graph.begin_write().unwrap();
        graph.set_property_node(id, "k", Value::Null).unwrap();
        graph.commit_write();
        let ts = graph.commit_ts();
        assert_eq!(
            graph.node_prop_at(id, ts, "k").unwrap(),
            None,
            "the delete sticks"
        );
        assert_eq!(
            graph
                .node_at(id, ts)
                .unwrap()
                .expect("a visible node")
                .properties
                .get("k"),
            None,
            "the materialized row agrees"
        );
        assert!(
            !graph
                .node_prop_keys_at(id, ts)
                .unwrap()
                .iter()
                .any(|key| key == "k"),
            "the key set agrees"
        );
        // The older snapshot still sees the base row.
        assert_eq!(graph.node_prop_at(id, base, "k").unwrap(), Some(k));
    }
}

/// A tombstoned restored row answers "gone" from both tiers: no visible
/// version, so neither the compact record nor the source speaks for it.
#[test]
fn reader_write_delete_hides_the_row_store_on_and_store_off() {
    for graph in both(4) {
        let base = graph.commit_ts();
        let id = 3;
        let (k, _) = promoted(&graph, id, base);
        graph.begin_write().unwrap();
        graph.delete_node(id, false).unwrap();
        graph.commit_write();
        let ts = graph.commit_ts();
        assert_eq!(graph.node_at(id, ts).unwrap(), None, "the node is gone");
        assert_eq!(graph.node_prop_at(id, ts, "k").unwrap(), None);
        assert!(graph.node_prop_keys_at(id, ts).unwrap().is_empty());
        // The older snapshot still sees the base row.
        assert_eq!(graph.node_prop_at(id, base, "k").unwrap(), Some(k));
        assert!(graph.node_at(id, base).unwrap().is_some());
    }
}

/// An aborted write leaves the base row unchanged: the copy-on-write's
/// versions are dropped, and the restored row reads its promoted keys from
/// the source again.
#[test]
fn reader_write_abort_leaves_the_base_row_store_on_and_store_off() {
    for graph in both(4) {
        let base = graph.commit_ts();
        let id = 1;
        let before = graph
            .node_at(id, base)
            .unwrap()
            .expect("a visible node")
            .properties;
        let (k, name) = promoted(&graph, id, base);
        graph.begin_write().unwrap();
        graph.set_property_node(id, "other", Value::Int(1)).unwrap();
        graph.set_property_node(id, "k", Value::Null).unwrap();
        graph.abort_write().unwrap();
        assert_eq!(graph.commit_ts(), base, "an abort publishes nothing");
        assert_eq!(
            graph
                .node_at(id, base)
                .unwrap()
                .expect("a visible node")
                .properties,
            before,
            "the base row is unchanged"
        );
        assert_eq!(promoted(&graph, id, base), (k, name));
    }
}

/// An older snapshot resolves the base row from the compact record's
/// residual and the source's promoted columns, whatever the later write.
#[test]
fn reader_write_mvcc_older_timestamp_serves_the_base_row_store_on_and_store_off() {
    for graph in both(4) {
        let base = graph.commit_ts();
        let id = 2;
        let (k, name) = promoted(&graph, id, base);
        graph.begin_write().unwrap();
        graph.set_property_node(id, "k", Value::Int(99)).unwrap();
        graph
            .set_property_node(id, "name", Value::String(Arc::from("written")))
            .unwrap();
        graph.commit_write();
        let ts = graph.commit_ts();
        // The older snapshot still answers the base row from both tiers.
        assert_eq!(
            promoted(&graph, id, base),
            (k.clone(), name.clone()),
            "the base row at the older timestamp"
        );
        assert_eq!(
            graph.node_prop_at(id, base, "other").unwrap(),
            Some(Value::Int(id * 7))
        );
        // The newer one answers the written row.
        assert_eq!(
            promoted(&graph, id, ts),
            (Value::Int(99), Value::String(Arc::from("written")))
        );
    }
}

/// The write overlay resolves a row from the live tier then the base tier:
/// the scratch's snapshot arm reads the source, a write to another key keeps
/// the promoted row in the scratch copy, and a scratch delete shadows it.
#[test]
fn reader_write_overlay_resolves_live_then_base_store_on() {
    let graph = store_on(4, 2);
    let base = graph.commit_ts();
    let id = 2;
    let (k, name) = promoted(&graph, id, base);
    let scratch = write_scratch(&graph);
    let view = ExecGraph::write(&graph, &scratch);

    assert_eq!(
        view.node_prop(id, "k").unwrap(),
        Some(k.clone()),
        "the base tier"
    );
    view.set_property_node(id, "other", Value::Int(1)).unwrap();
    assert_eq!(
        view.node_prop(id, "k").unwrap(),
        Some(k.clone()),
        "the live tier's copy keeps the promoted row"
    );
    assert_eq!(view.node_prop(id, "name").unwrap(), Some(name.clone()));
    view.set_property_node(id, "k", Value::Null).unwrap();
    assert_eq!(
        view.node_prop(id, "k").unwrap(),
        None,
        "the live tier shadows the base"
    );
}

/// A scan predicate on a promoted key still admits the matching rows: the
/// inline gate declines the key (its value is the source's), and the generic
/// path resolves it through the column source.
#[test]
fn reader_write_scan_predicate_serves_the_promoted_key_store_on() {
    let graph = store_on(8, 2);
    let result = exec_cypher(&graph, "MATCH (n:Item) WHERE n.k = 3 RETURN n.k AS k");
    let k = crate::exec::test_support::column(&result, "k", |value| match value {
        Value::Int(value) => Some(*value),
        _ => None,
    });
    assert_eq!(k, vec![3], "the source's promoted values gate the scan");
}
