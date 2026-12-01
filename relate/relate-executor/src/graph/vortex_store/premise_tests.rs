//! ADR-0734 point 8's first slice, reader by reader: one promoted premise
//! key a store-on restore leaves to the column source, and every reader of
//! `LiveNode.props` serving it from there — the point read, `to_node` /
//! export, the checkpoint writer's materialization, the equality/label index
//! build and recheck, mutation copy-on-write, the write overlay, and memory
//! accounting. The graph here is a restored shape: `load_checkpoint_nodes`
//! installs the compact skeleton WITHOUT the premise key (as the store-on
//! loader does), and the attached column source holds it.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Node, NodeId, PropertyMap, Value};
use relate_engine_api::GraphExport;

use crate::exec::test_support::write_scratch;
use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::row_group::{Cells, InputColumn, RowGroupTable};
use super::ColumnSource;

/// The premise key under test.
const PREMISE: &str = "k";

fn int_col(name: &str, values: Vec<Option<i64>>) -> InputColumn {
    InputColumn {
        name: name.into(),
        cells: Cells::Int(values),
    }
}

fn node(id: NodeId, other: i64) -> Node {
    Node {
        id,
        labels: Arc::new(vec!["N".to_string()]),
        properties: PropertyMap::share(PropertyMap::from(BTreeMap::from([(
            "other".to_string(),
            Value::Int(other),
        )]))),
    }
}

/// A restored graph of five `:N` nodes whose compact records lack `k`, with
/// one attached column source carrying `k` for the same ids — the exact
/// shape a store-on premise restore leaves. Returns the graph and the
/// premise values by id.
fn restored_population() -> (Graph, Vec<i64>) {
    let g = Graph::default();
    // A commit timestamp above the restore birth, as a real checkpoint open
    // sets before loading; the rows restore at `RESTORED_XMIN`.
    g.set_commit_ts(4);
    let values: Vec<i64> = vec![10, 20, 20, 40, 50];
    let nodes: Vec<Node> = (0..values.len() as i64).map(|i| node(i, i * 7)).collect();
    g.load_checkpoint_nodes(&nodes).unwrap();
    g.finish_restore();

    let ids: Vec<i64> = (0..values.len() as i64).collect();
    let cells: Vec<Option<i64>> = values.iter().map(|v| Some(*v)).collect();
    let table = RowGroupTable::write(&ids, &[int_col(PREMISE, cells)], 1024).expect("write part");
    let source = Arc::new(ColumnSource::new(vec![table], 1 << 20, g.commit_ts()));
    assert!(
        g.attach_column_source(source),
        "a source is already attached"
    );
    g.configure_premise_key(PREMISE);
    (g, values)
}

fn premise_kid(g: &Graph) -> u32 {
    g.interned_id(PREMISE).expect("the premise key is interned")
}

#[test]
fn premise_slice_point_read_serves_the_source() {
    let (g, values) = restored_population();
    let ts = g.commit_ts();
    let kid = premise_kid(&g);
    for (id, &want) in values.iter().enumerate() {
        // The interned-key point read (the PropStore seam) …
        assert_eq!(
            g.node_prop_id_at(id as NodeId, ts, kid),
            Some(Value::Int(want)),
            "node {id} point read by id"
        );
        // … and the by-name read resolve the same value through the source.
        assert_eq!(
            g.node_prop_at(id as NodeId, ts, PREMISE),
            Some(Value::Int(want)),
            "node {id} point read by name"
        );
    }
}

#[test]
fn premise_slice_node_at_export_and_keys_serve_the_source() {
    let (g, values) = restored_population();
    let ts = g.commit_ts();
    for (id, &want) in values.iter().enumerate() {
        let id = id as NodeId;
        // `node_at` (the `to_node` materialization) carries the premise key.
        let node = g.node_at(id, ts).expect("a visible node");
        assert_eq!(node.properties.get(PREMISE), Some(&Value::Int(want)));
        // The graph-export wrapper the storage writer reads is the same read.
        let exported = GraphExport::node_at(&g, id, ts).expect("a visible node");
        assert_eq!(exported.properties, node.properties);
        // The key set includes it.
        assert!(
            g.node_prop_keys_at(id, ts).iter().any(|key| key == PREMISE),
            "node {id} key set omits the premise key"
        );
    }
}

#[test]
fn premise_slice_equality_index_build_and_recheck_serve_the_source() {
    let (g, values) = restored_population();
    let kid = premise_kid(&g);
    let lid = g.interned_id("N").expect("the label is interned");

    // The (label, key) build walks every version's value; a restored
    // version's premise key comes from the source.
    for (id, &want) in values.iter().enumerate() {
        let mut posted = Vec::new();
        g.for_each_node_pair_value(id as i64, lid, kid, |value, _| posted.push(value.clone()));
        assert_eq!(
            posted,
            vec![Value::Int(want)],
            "node {id} pair build posts the source's value"
        );
    }

    // The recheck filters candidates by the same source read: `k = 20`
    // matches ids 1 and 2, nothing else.
    let ts = g.commit_ts();
    let rechecked = g.finish_ids(0..5i64, &["N".to_string()], PREMISE, ts, |value| {
        *value == Value::Int(20)
    });
    assert_eq!(rechecked, vec![1, 2]);
}

#[test]
fn premise_slice_mutation_copy_on_write_merges_the_source_value() {
    let (g, values) = restored_population();
    let id = 1i64;
    let kid = premise_kid(&g);

    // A write on a different key copies the full row: the premise key is
    // merged into the live record before the edit.
    g.begin_write().unwrap();
    g.set_property_node(id, "other", Value::Int(999));
    g.commit_write();
    let ts = g.commit_ts();
    assert_eq!(
        g.node_prop_id_at(id, ts, kid),
        Some(Value::Int(values[id as usize]))
    );
    assert_eq!(
        g.node_at(id, ts).unwrap().properties.get("other"),
        Some(&Value::Int(999))
    );

    // A later delete of the premise key removes a value that is really
    // there — the source must not resurrect it through the restored absence.
    g.begin_write().unwrap();
    g.set_property_node(id, PREMISE, Value::Null);
    g.commit_write();
    let ts = g.commit_ts();
    assert_eq!(g.node_prop_id_at(id, ts, kid), None, "the delete sticks");
    assert_eq!(
        g.node_at(id, ts).unwrap().properties.get(PREMISE),
        None,
        "the materialized row agrees"
    );
}

#[test]
fn premise_slice_write_overlay_reads_the_source_value() {
    let (g, values) = restored_population();
    let id = 2i64;
    let scratch = write_scratch(&g);
    let view = ExecGraph::write(&g, &scratch);

    // The overlay's snapshot arm reads the source.
    assert_eq!(
        view.node_prop(id, PREMISE),
        Some(Value::Int(values[id as usize]))
    );

    // A write to a different key shadows the base with a full copy that
    // keeps the premise key …
    view.set_property_node(id, "other", Value::Int(1));
    assert_eq!(
        view.node_prop(id, PREMISE),
        Some(Value::Int(values[id as usize])),
        "the write keeps the premise key"
    );
    // … and a delete of the premise key shadows it away.
    view.set_property_node(id, PREMISE, Value::Null);
    assert_eq!(
        view.node_prop(id, PREMISE),
        None,
        "the overlay delete sticks"
    );
}

#[test]
fn premise_slice_memory_accounting_counts_the_source() {
    let (g, values) = restored_population();
    let ts = g.commit_ts();
    // The source's retained bytes are charged and reproduced by the
    // recount oracle, and a premise read's cache growth stays on it.
    assert!(
        g.column_source_structure_bytes() > 0,
        "the source is charged"
    );
    let before = g.used_bytes();
    for id in 0..values.len() as i64 {
        let _ = g.node_prop_id_at(id, ts, premise_kid(&g));
    }
    g.recompute_used();
    assert!(
        g.used_bytes() >= before,
        "reading the source never lowers the charge"
    );
    assert_eq!(
        g.used_bytes(),
        g.accounted_bytes(),
        "the recount oracle folds the source term"
    );
    assert!(
        g.column_source_structure_bytes() > 0,
        "the source's retained bytes stay counted"
    );
}
