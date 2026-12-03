//! The store-on checkpoint's part rewrite (ADR-0734 point 6): a checkpoint
//! rewrites only the parts a dirty id seeds — rebuilding their chunks from
//! the part's own file with the sealed delta rows folded in — and
//! republishes every clean part byte for byte.

use std::collections::BTreeMap;

use super::super::*;
use super::harness::{apply_commit, assert_reopens_as, manifest};
use crate::codec::parquet::{load_node_part, Origin};
use crate::{memory_store, CheckpointCut, Rewrite};
use relate_core::Value;
use relate_executor::Graph;

/// The promoted cells a seeded row carries: one `Int` key.
fn node_props(k: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([("k".to_string(), Value::Int(k))])
}

/// The automatic checkpoint's policy (ADR-0022 Decision 2): rewrite the
/// parts a dirty id seeds and keep every clean part untouched.
fn checkpoint_incremental(store: &StoreTarget, graph: &Graph, ts: u64) -> Result<()> {
    let cut = CheckpointCut::take(graph, 0, ts, None)?;
    crate::snapshot::native::checkpoint_at(store, &cut, Rewrite::Incremental)
}

/// Open the store store-on: one row-group table per parquet-wide part, the
/// promoted key dropped from the compact records.
fn restore_store_on(store: &StoreTarget, base: u64, parts: &[ShardPart]) -> Graph {
    let graph = Graph::default();
    graph.set_commit_ts(base);
    for part in parts {
        let bytes = get_object(store, &part.path).unwrap();
        load_node_part(&graph, bytes, Origin::Part(part.id_lo..part.id_hi)).unwrap();
    }
    graph.finish_restore();
    graph
}

#[test]
fn checkpoint_rewrite_rewrites_only_the_dirty_part_and_reopens_both_ways() {
    let store = memory_store();
    let seeded = Graph::default();
    seeded.begin_write().unwrap();
    for k in [1, 2] {
        seeded
            .create_node(vec!["Item".into()], node_props(k))
            .unwrap();
    }
    // A second id window: the default shard target's 262,144-id window puts
    // ids 0 and 1 in one part and these rows in the next.
    seeded.set_next_node_id(300_000);
    for k in [3, 4] {
        seeded
            .create_node(vec!["Item".into()], node_props(k))
            .unwrap();
    }
    let base = apply_commit(&seeded);
    checkpoint_incremental(&store, &seeded, base).unwrap();

    let before = manifest(&store).node_parts;
    assert_eq!(before.len(), 2, "{before:?}");
    let dirty = before
        .iter()
        .find(|part| part.id_lo == 0)
        .expect("the low window")
        .clone();
    let clean = before
        .iter()
        .find(|part| part.id_lo > 0)
        .expect("the high window")
        .clone();
    let clean_bytes = get_object(&store, &clean.path).unwrap();

    let graph = restore_store_on(&store, base, &before);
    assert_eq!(
        graph.column_source_parts(),
        2,
        "one table per restored part"
    );
    // One committed write in the low window; the checkpoint's dump rewrites
    // that part and the seal folds the delta row into its own chunks.
    graph.begin_write().unwrap();
    graph.set_property_node(0, "k", Value::Int(3)).unwrap();
    graph.commit_write();
    let ts = graph.commit_ts();
    graph.gc_versions();
    checkpoint_incremental(&store, &graph, ts).unwrap();
    graph.seal_column_delta(ts).unwrap();
    assert_eq!(
        graph.column_source_delta_rows(),
        0,
        "the seal folded the delta row"
    );

    // The rewritten part's chunks hold the written cell beside the clean
    // row's value, which only the part's own file carries.
    let group = graph
        .column_source_group_values(0, "k", 0)
        .unwrap()
        .expect("the part carries k");
    assert_eq!(group, vec![Value::Int(3), Value::Int(2)]);

    // Only the dirty window was rewritten; the clean part is the same
    // object, byte for byte.
    let after = manifest(&store).node_parts;
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(
        after.iter().any(|part| part.path == clean.path),
        "the clean part is republished, got {after:?}"
    );
    assert!(
        !after.iter().any(|part| part.path == dirty.path),
        "the dirty part is rewritten, got {after:?}"
    );
    assert_eq!(
        get_object(&store, &clean.path).unwrap(),
        clean_bytes,
        "the clean part's file is untouched"
    );

    // Both arms reopen to the committed data: store-on from the new parts,
    // store-off through the open's ordinary load.
    let reopened_on = restore_store_on(&store, ts, &after);
    for (id, k) in [(0, 3), (1, 2), (300_000, 3), (300_001, 4)] {
        let properties = &reopened_on
            .node_at(id, ts)
            .unwrap()
            .unwrap_or_else(|| panic!("node {id} reopens"))
            .properties;
        assert_eq!(properties.get("k"), Some(&Value::Int(k)), "node {id}");
    }
    assert_reopens_as(&store, &graph);
}
