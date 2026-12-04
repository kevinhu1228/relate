//! ADR-0734 point 8's builder readers, store-on versus store-off: the label
//! index, the declared and lazy equality postings with their re-checks, the
//! heap census, the per-key statistics, the constraint-key map and its
//! simulation, and the vector matrix all read a restored row's promoted
//! properties from the column source's row groups instead of the compact
//! records. Each stores the same rows twice — the store-on graph drops the
//! promoted key from its compact records and carries it in the attached
//! source — so every reader's answer must equal the store-off one, and the
//! equality build must hold one decoded group whatever the row-group count.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_catalog::ConstraintDef;
use relate_core::{Node, PropertyMap, Value};
use relate_model::ConstraintType;

use crate::graph::Graph;
use crate::group_key::GroupKey;
use crate::redo::RedoOp;

use super::column_source::take_stream_peak;
use super::test_table::{ints, store_off as off_fixture, store_on as on_fixture, table};
use super::ColumnSource;

/// The promoted key the store-on compact records drop.
const PROMOTED: &str = "k";

/// One population row's properties: a unique `i`, a low-cardinality `name`,
/// and the promoted key `k`.
fn props(i: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("i".to_string(), Value::Int(i)),
        (
            "name".to_string(),
            Value::String(format!("n{}", i % 7).into()),
        ),
        (PROMOTED.to_string(), Value::Int(i % 16)),
    ])
}

/// The store-off arm of this population, its indexes built for the readers.
fn store_off(rows: i64) -> Graph {
    let graph = off_fixture(rows, props);
    graph.rebuild_indexes().unwrap();
    graph
}

/// The store-on arm: the same rows restored, the compact records holding
/// every key but the promoted `k`, which the attached source carries.
fn store_on(rows: i64, group_rows: usize) -> Graph {
    let cells: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    let graph = on_fixture(rows, group_rows, props, vec![(PROMOTED, ints(cells))], true);
    graph.rebuild_indexes().unwrap();
    graph
}

/// The label index and both posting families answer the store-off content
/// from the streamed source column, and the seeks re-check the same ids.
#[test]
fn reader_index_label_and_postings_match_store_off() {
    let rows = 64;
    let off = store_off(rows);
    let on = store_on(rows, 8);
    assert_eq!(
        on.label_count("Item"),
        off.label_count("Item"),
        "the label index holds the same bucket"
    );
    assert_eq!(off.label_count("Item"), rows as u64);

    // The lazy equality postings: unique ids per `i`, 16 buckets on `k`.
    for value in 0..16 {
        let mut on_ids = on
            .equality_postings("Item", PROMOTED, &Value::Int(value))
            .unwrap();
        let mut off_ids = off
            .equality_postings("Item", PROMOTED, &Value::Int(value))
            .unwrap();
        on_ids.sort_unstable();
        off_ids.sort_unstable();
        assert_eq!(on_ids, off_ids, "equality bucket for k = {value}");
    }

    // The declared RANGE pair's build and its re-check.
    on.materialize_range_index("Item", PROMOTED).unwrap();
    off.materialize_range_index("Item", PROMOTED).unwrap();
    let seek = BTreeMap::from([(PROMOTED.to_string(), Value::Int(3))]);
    let labels = vec!["Item".to_string()];
    assert_eq!(
        on.lookup_nodes_at(&labels, &seek, on.commit_ts())
            .unwrap()
            .unwrap(),
        off.lookup_nodes_at(&labels, &seek, off.commit_ts())
            .unwrap()
            .unwrap(),
        "the declared pair serves the same ids"
    );
    assert!(!off
        .lookup_nodes_at(&labels, &seek, off.commit_ts())
        .unwrap()
        .unwrap()
        .is_empty());
}

/// The eager per-version pair walk — the incremental index path's one value
/// read — serves a restored row's promoted value from the source, the same
/// value the store-off record carries.
#[test]
fn reader_index_pair_walk_serves_the_promoted_value_store_on() {
    let on = store_on(8, 4);
    let lid = on.interned_id("Item").expect("the label is interned");
    let kid = on
        .interned_id(PROMOTED)
        .expect("the promoted key is interned");
    let ts = on.commit_ts();
    for id in on.all_node_ids_at(ts) {
        let mut values = Vec::new();
        on.for_each_node_pair_value(id, lid, kid, |value, _| values.push(value.clone()))
            .unwrap();
        assert_eq!(values, vec![Value::Int(id % 16)], "node {id} pair walk");
    }
}

/// The per-key statistics of the promoted key publish the store-off
/// figures: the source's streamed column feeds the same accumulators.
#[test]
fn reader_index_key_stats_match_store_off() {
    let off = store_off(200);
    let on = store_on(200, 16);
    for graph in [&off, &on] {
        assert!(graph.key_stats_named("Item", PROMOTED).is_none());
        assert_eq!(graph.build_pending_key_stats(usize::MAX, || true), 1);
    }
    let off_stats = off.key_stats_named("Item", PROMOTED).expect("published");
    let on_stats = on.key_stats_named("Item", PROMOTED).expect("published");
    assert_eq!(on_stats.count, off_stats.count);
    assert_eq!(on_stats.declined, off_stats.declined);
    assert_eq!(on_stats.distinct, off_stats.distinct);
    assert_eq!(on_stats.min, off_stats.min);
    assert_eq!(on_stats.max, off_stats.max);
    assert_eq!(on_stats.numeric_count, off_stats.numeric_count);
    assert_eq!(on_stats.int_sum, off_stats.int_sum);
    assert!(off_stats.count > 0);
}

/// The heap census counts a restored row's promoted cells the compact record
/// no longer holds — the source's streamed values — so its totals equal the
/// store-off walk.
#[cfg(feature = "research")]
#[test]
fn reader_index_census_matches_store_off() {
    let off = store_off(64);
    let on = store_on(64, 8);
    let off_census = off.heap_census();
    let on_census = on.heap_census();
    assert_eq!(
        on_census.node_props, off_census.node_props,
        "the promoted column's cells are counted once each"
    );
    assert_eq!(
        on_census.node_string_bytes, off_census.node_string_bytes,
        "no string is counted twice"
    );
}

/// The constraint-key backfill and the admission simulation read the
/// promoted key from the source: the committed map holds the same
/// tuples and a duplicate edit is rejected exactly as store-off.
#[test]
fn reader_index_constraint_verdicts_match_store_off() {
    let off = store_off(64);
    let on = store_on(64, 8);
    let def = || ConstraintDef {
        name: "u".to_string(),
        relationship: false,
        label: "Item".to_string(),
        properties: vec![PROMOTED.to_string()],
        kind: ConstraintType::Unique.as_str().to_string(),
        property_type: None,
        enforced_label: None,
    };
    for graph in [&off, &on] {
        graph
            .apply_redo(
                vec![RedoOp::create_constraint(def())],
                graph.commit_ts() + 1,
            )
            .unwrap();
    }
    let tuple = |value: i64| {
        vec![GroupKey::for_property_index(&Value::Int(value)).expect("keyable")].into_boxed_slice()
    };
    for value in 0..16 {
        assert_eq!(
            on.constraint_key_holder_count("u", &tuple(value)),
            off.constraint_key_holder_count("u", &tuple(value)),
            "constraint tuple k = {value}"
        );
    }
    assert!(off.constraint_key_holder_count("u", &tuple(3)) > 0);

    // The simulation's committed view reads the source too: moving node 0's
    // `k` onto node 1's committed value conflicts, as store-off.
    let first = on.all_node_ids_at(on.commit_ts())[0];
    let mut on_admission = on.begin_constraint_admission();
    let mut off_admission = off.begin_constraint_admission();
    let edit = |id: i64| {
        vec![RedoOp::SetNodeProp {
            id,
            key: PROMOTED.to_string(),
            value: Value::Int(1),
        }]
    };
    let on_verdict = on_admission.admit(&edit(first)).is_err();
    let off_verdict = off_admission.admit(&edit(first)).is_err();
    assert_eq!(
        on_verdict, off_verdict,
        "the simulation's source-read committed view answers the same verdict"
    );
    assert!(off_verdict, "the duplicate edit is a conflict store-off");
}

/// The vector matrix's carrier read serves a restored row's promoted value
/// from the source: the packed rows equal the store-off matrix.
#[test]
fn reader_index_vector_matrix_matches_store_off() {
    let floats = |i: i64| {
        Value::List(Arc::new(vec![
            Value::Float(i as f64),
            Value::Float((i % 3) as f64),
        ]))
    };
    let make = |drop_promoted: bool| {
        let graph = Graph::default();
        graph.set_commit_ts(16);
        let nodes: Vec<Node> = (0..32)
            .map(|i| {
                let mut properties = props(i);
                properties.insert("v".to_string(), floats(i));
                if drop_promoted {
                    properties.remove(PROMOTED);
                }
                Node {
                    id: i,
                    labels: Arc::new(vec!["Item".to_string()]),
                    properties: PropertyMap::share(PropertyMap::from(properties)),
                }
            })
            .collect();
        graph.load_checkpoint_nodes(&nodes).unwrap();
        graph.finish_restore();
        if drop_promoted {
            let ts = graph.commit_ts();
            let ids = graph.all_node_ids_at(ts);
            let cells: Vec<Option<i64>> = (0..32).map(|i| Some(i % 16)).collect();
            let part = table(&ids, vec![(PROMOTED, ints(cells))], 8);
            graph.attach_column_source(Arc::new(ColumnSource::new(vec![part], 1 << 20, ts)));
        }
        graph.rebuild_indexes().unwrap();
        graph
    };
    let mut rows = Vec::new();
    for graph in [&make(false), &make(true)] {
        let ts = graph.commit_ts();
        let scan = graph
            .with_vector_matrix("Item", "v", ts, 2, |matrix| {
                let mut rows: Vec<(i64, Vec<f32>)> =
                    matrix.rows().map(|(id, row)| (id, row.to_vec())).collect();
                rows.sort_by_key(|(id, _)| *id);
                rows
            })
            .expect("a store-on matrix reads its rows")
            .expect("the matrix serves the exact rows");
        rows.push(scan);
    }
    assert_eq!(rows[0], rows[1], "the packed rows match store-off");
    assert!(!rows[0].is_empty());
}

/// The lazy equality postings build streams the source's column: its
/// transient state is one decoded group whatever the row-group count, and
/// the build never enters the bounded decode cache.
#[test]
fn reader_index_equality_build_stream_independent_of_group_count() {
    // The same four rows per group, eight groups versus sixty-four.
    let short = store_on(32, 4);
    let long = store_on(256, 4);
    let mut peaks = Vec::new();
    let mut buckets = Vec::new();
    for graph in [&short, &long] {
        let _ = take_stream_peak();
        let ids = graph
            .equality_postings("Item", PROMOTED, &Value::Int(1))
            .unwrap();
        peaks.push(take_stream_peak());
        buckets.push(ids.len());
    }
    assert!(
        peaks[0] > 0,
        "the build streamed a decoded group through the source"
    );
    assert_eq!(
        peaks[0], peaks[1],
        "the build holds one group, independent of the row-group count"
    );
    assert!(
        buckets[1] > buckets[0],
        "the longer source's build covered more groups"
    );
}
