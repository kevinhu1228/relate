//! ADR-0734 points 7-8 for the materialization and export readers: a node
//! read merges EVERY promoted key the column source carries with the
//! residual compact record, not just one configured slice key. The graph
//! here is a restored shape — `load_checkpoint_nodes` installs the compact
//! skeleton without the promoted keys, as the store-on loader does, and the
//! attached source holds three promoted keys of three types beside the
//! residual `other` key.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Node, PropertyMap, Value};
use relate_engine_api::GraphExport;

use crate::graph::Graph;

use super::test_table::{bools, ints, strings, table};
use super::ColumnSource;

/// The promoted keys the source holds.
const PROMOTED: [&str; 3] = ["age", "name", "ok"];

fn node(id: i64, other: i64) -> Node {
    Node {
        id,
        labels: Arc::new(vec!["N".to_string()]),
        properties: PropertyMap::share(PropertyMap::from(BTreeMap::from([(
            "other".to_string(),
            Value::Int(other),
        )]))),
    }
}

/// A restored graph of three `:N` nodes whose compact records keep only the
/// residual `other` key, with one attached column source carrying `age`,
/// `name` and `ok` for the same ids. Returns the graph and each row's
/// promoted values.
fn restored_population() -> (Graph, Vec<(i64, String, bool)>) {
    let g = Graph::default();
    // A commit timestamp above the restore birth, as a real checkpoint open
    // sets before loading; the rows restore at `RESTORED_XMIN`.
    g.set_commit_ts(4);
    let rows: Vec<(i64, String, bool)> = vec![
        (10, "a".to_string(), true),
        (20, "b".to_string(), false),
        (30, "c".to_string(), true),
    ];
    let nodes: Vec<Node> = (0..rows.len() as i64).map(|i| node(i, i * 7)).collect();
    g.load_checkpoint_nodes(&nodes).unwrap();
    g.finish_restore();

    let ids: Vec<i64> = (0..rows.len() as i64).collect();
    let age: Vec<Option<i64>> = rows.iter().map(|(age, _, _)| Some(*age)).collect();
    let name: Vec<Option<String>> = rows.iter().map(|(_, name, _)| Some(name.clone())).collect();
    let ok: Vec<Option<bool>> = rows.iter().map(|(_, _, ok)| Some(*ok)).collect();
    let part = table(
        &ids,
        vec![
            ("age", ints(age)),
            ("name", strings(name)),
            ("ok", bools(ok)),
        ],
        1024,
    );
    let source = Arc::new(ColumnSource::new(vec![part], 1 << 20, g.commit_ts()));
    assert!(
        g.attach_column_source(source),
        "a source is already attached"
    );
    (g, rows)
}

#[test]
fn reader_export_materialization_merges_every_promoted_key() {
    let (g, rows) = restored_population();
    let ts = g.commit_ts();
    for (id, (age, name, ok)) in rows.iter().enumerate() {
        let id = id as i64;
        // The `to_node` materialization carries every promoted key …
        let node = g.node_at(id, ts).unwrap().expect("a visible node");
        assert_eq!(node.properties.get("age"), Some(&Value::Int(*age)));
        assert_eq!(
            node.properties.get("name"),
            Some(&Value::String(Arc::from(name.as_str())))
        );
        assert_eq!(node.properties.get("ok"), Some(&Value::Bool(*ok)));
        // … beside the residual compact entry.
        assert_eq!(
            node.properties.get("other"),
            Some(&Value::Int(id * 7)),
            "node {id} keeps its residual key"
        );
        // The graph-export wrapper the storage writer reads is the same read.
        let exported = GraphExport::node_at(&g, id, ts)
            .unwrap()
            .expect("a visible node");
        assert_eq!(exported.properties, node.properties);
    }
}

#[test]
fn reader_export_prop_keys_and_point_reads_serve_every_promoted_key() {
    let (g, rows) = restored_population();
    let ts = g.commit_ts();
    for (id, (age, name, ok)) in rows.iter().enumerate() {
        let id = id as i64;
        let keys = g.node_prop_keys_at(id, ts).unwrap();
        for key in PROMOTED.into_iter().chain(["other"]) {
            assert!(
                keys.iter().any(|present| present == key),
                "node {id} key set omits {key}"
            );
        }
        // Every promoted key point-reads from the source; the residual key
        // stays on the compact record.
        assert_eq!(
            g.node_prop_at(id, ts, "age").unwrap(),
            Some(Value::Int(*age))
        );
        assert_eq!(
            g.node_prop_at(id, ts, "name").unwrap(),
            Some(Value::String(Arc::from(name.as_str())))
        );
        assert_eq!(
            g.node_prop_at(id, ts, "ok").unwrap(),
            Some(Value::Bool(*ok))
        );
        assert_eq!(
            g.node_prop_at(id, ts, "other").unwrap(),
            Some(Value::Int(id * 7))
        );
    }
}

#[test]
fn reader_export_label_rebuild_never_reads_the_source() {
    let (g, _) = restored_population();
    let before = g.column_source_structure_bytes();
    g.rebuild_indexes().unwrap();
    assert_eq!(
        g.column_source_structure_bytes(),
        before,
        "the open's label rebuild reads no promoted column"
    );
}
