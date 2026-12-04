//! The seal step (ADR-0734 point 6): a checkpoint folds the committed delta
//! rows into rewritten base chunks and drops their delta entries. A row is
//! folded only when its committed state at the cut is the whole story — no
//! older version a snapshot pin keeps, no write newer than the cut — so an
//! older timestamp still answers the pre-write value and a row a pinned
//! reader can still see stays in the delta. Each test reads the base chunks
//! through the source's own decoded groups, so "folded" is observed on the
//! base tier, not inferred from the live row.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use relate_core::{Node, NodeId, PropertyMap, Value};

use crate::graph::Graph;

use super::test_table::{ints, store_on as fixture, strings, table};
use super::ColumnSource;

/// The store-on fixture: `rows` restored rows carrying the promoted `k`
/// (`i % 16`) and `name` (`n{i % 7}`) keys, one part, `group_rows`-row
/// groups. The compact records hold the residual `other` key alone.
fn store_on(rows: i64, group_rows: usize) -> Graph {
    let k: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    let name: Vec<Option<String>> = (0..rows).map(|i| Some(format!("n{}", i % 7))).collect();
    fixture(
        rows,
        group_rows,
        |i| {
            BTreeMap::from([
                ("other".to_string(), Value::Int(i * 7)),
                ("k".to_string(), Value::Int(i % 16)),
                (
                    "name".to_string(),
                    Value::String(format!("n{}", i % 7).into()),
                ),
            ])
        },
        vec![("k", ints(k)), ("name", strings(name))],
        true,
    )
}

/// The value the base group holding row `row` carries for `key` (`None` for
/// the group's absent cell).
fn base_value(graph: &Graph, part: usize, key: &str, group: usize, row: usize) -> Option<Value> {
    graph
        .column_source_group_values(part, key, group)
        .expect("the base decodes")
        .expect("the part carries the key")
        .get(row)
        .cloned()
        .filter(|value| !value.is_null())
}

/// A store-on graph of eight rows in two parts, `k = i` carried only by the
/// base tier — the loader's shape.
fn two_part_store_on() -> Graph {
    let graph = Graph::default();
    graph.set_commit_ts(16);
    let nodes: Vec<Node> = (0..8)
        .map(|i| Node {
            id: i,
            labels: Arc::new(vec!["Item".to_string()]),
            properties: PropertyMap::share(PropertyMap::new()),
        })
        .collect();
    graph.load_checkpoint_nodes(&nodes).unwrap();
    graph.finish_restore();
    let ts = graph.commit_ts();
    let ids = graph.all_node_ids_at(ts);
    let cells = |start: i64| vec![("k", ints((start..start + 4).map(Some).collect()))];
    let tables = vec![table(&ids[..4], cells(0), 2), table(&ids[4..], cells(4), 2)];
    assert!(graph.attach_column_source(Arc::new(ColumnSource::new(tables, 1 << 20, ts))));
    graph
}

/// A committed write over the store-on fixture: `SET k` and `SET name` on
/// one row and a delete of another.
fn write_and_delete(graph: &Graph) {
    graph.begin_write().unwrap();
    graph.set_property_node(1, "k", Value::Int(999)).unwrap();
    graph
        .set_property_node(1, "name", Value::String(Arc::from("written")))
        .unwrap();
    graph.delete_node(6, false).unwrap();
    graph.commit_write();
}

/// A checkpoint's post-dump GC, then the seal at the cut.
fn seal(graph: &Graph, ts: u64) {
    graph.gc_versions();
    graph
        .seal_column_delta(ts)
        .expect("the seal folds the delta");
}

/// The seal folds a committed write's promoted cells into the part's base
/// chunks, drops the deleted row's base row, and empties the delta — the
/// base tier then answers the written value and the row is gone from its
/// group.
#[test]
fn delta_seal_folds_committed_rows_into_the_base_and_drops_the_delta() {
    let graph = store_on(8, 2);
    write_and_delete(&graph);
    let ts = graph.commit_ts();

    assert_eq!(
        graph.column_source_delta_rows(),
        2,
        "the two changed rows are the whole delta"
    );
    assert!(
        !graph.columnar_serves_batch(ts, &[1]),
        "the written row is the live tier's before the seal"
    );

    seal(&graph, ts);

    assert_eq!(graph.column_source_delta_rows(), 0, "the delta is dropped");
    assert!(
        graph.columnar_serves_batch(ts, &[1, 6]),
        "the source answers both rows after the seal"
    );
    // Id 1 sits in part 0's group 0 (ids 0 and 1): the base chunk now holds
    // the written cells.
    assert_eq!(base_value(&graph, 0, "k", 0, 1), Some(Value::Int(999)));
    assert_eq!(
        base_value(&graph, 0, "name", 0, 1),
        Some(Value::String(Arc::from("written")))
    );
    // Id 6 was in group 3 (ids 6 and 7); the deleted row left the group.
    assert_eq!(
        base_value(&graph, 0, "k", 3, 0),
        Some(Value::Int(7)),
        "the deleted row's slot is gone and id 7 moved into it"
    );
    assert_eq!(base_value(&graph, 0, "k", 3, 1), None);

    // The reads agree with the committed state, and the memory charge is
    // still the recount oracle's.
    assert_eq!(
        graph.node_prop_at(1, ts, "k").unwrap(),
        Some(Value::Int(999))
    );
    assert_eq!(graph.node_prop_at(6, ts, "k").unwrap(), None);
    graph.recompute_used();
    assert_eq!(
        graph.used_bytes(),
        graph.accounted_bytes(),
        "the seal's charge stays in structure_bytes"
    );
}

/// A row a snapshot pin keeps an older version of stays in the delta: the
/// seal never overwrites a base chunk a pinned read can still reach, so the
/// older timestamp answers the pre-write value. Once the pin is gone and GC
/// drops the version, the next seal folds it.
#[test]
fn delta_seal_older_timestamp_still_sees_the_pre_write_value() {
    let graph = store_on(4, 2);
    let base = graph.commit_ts();
    let pin = graph.pin_now().unwrap();
    let before = graph.node_prop_at(2, base, "k").unwrap();
    assert_eq!(before, Some(Value::Int(2)));

    graph.begin_write().unwrap();
    graph.set_property_node(2, "k", Value::Int(99)).unwrap();
    graph.commit_write();
    let ts = graph.commit_ts();
    graph.gc_versions();
    graph.seal_column_delta(ts).unwrap();

    assert_eq!(
        graph.column_source_delta_rows(),
        1,
        "a pinned older version keeps its row in the delta"
    );
    assert_eq!(
        graph.node_prop_at(2, base, "k").unwrap(),
        before,
        "the older timestamp still sees the pre-write value"
    );
    assert_eq!(
        graph.node_prop_at(2, ts, "k").unwrap(),
        Some(Value::Int(99))
    );

    drop(pin);
    seal(&graph, ts);
    assert_eq!(graph.column_source_delta_rows(), 0, "the row folds");
    assert_eq!(
        base_value(&graph, 0, "k", 1, 0),
        Some(Value::Int(99)),
        "the base chunk now carries the committed value"
    );
}

/// An aborted write leaves the base chunks and the delta exactly as they
/// were: the feed's pending set is cleared without ever reaching the source.
#[test]
fn delta_seal_aborted_write_leaves_base_and_delta_unchanged() {
    let graph = store_on(4, 2);
    let ts = graph.commit_ts();
    let before = graph.column_source_group_values(0, "k", 0).unwrap();
    graph.begin_write().unwrap();
    graph.set_property_node(1, "k", Value::Int(88)).unwrap();
    graph
        .set_property_node(1, "name", Value::String(Arc::from("ghost")))
        .unwrap();
    graph.abort_write().unwrap();

    assert_eq!(
        graph.column_source_delta_rows(),
        0,
        "an abort never dirties"
    );
    seal(&graph, ts);
    assert_eq!(graph.column_source_delta_rows(), 0);
    assert_eq!(
        graph.column_source_group_values(0, "k", 0).unwrap(),
        before,
        "the base chunk is unchanged"
    );
    assert_eq!(graph.node_prop_at(1, ts, "k").unwrap(), Some(Value::Int(1)));
}

/// A seal that refuses partway leaves every row consistent: the parts it
/// folded answer from the base, the rest stay in the delta and answer from
/// the live tier, and the memory charge is the recount oracle's.
#[test]
fn delta_seal_crash_midway_keeps_every_row_consistent() {
    let graph = two_part_store_on();
    let base = graph.commit_ts();

    graph.begin_write().unwrap();
    graph.set_property_node(1, "k", Value::Int(999)).unwrap();
    graph.set_property_node(5, "k", Value::Int(555)).unwrap();
    graph.commit_write();
    let ts = graph.commit_ts();
    assert_eq!(graph.column_source_delta_rows(), 2);
    graph.gc_versions();

    let failed = super::with_seal_fault_after(1, || graph.seal_column_delta(ts));
    assert!(
        failed.is_err(),
        "the injected fault refuses the second part"
    );
    assert_eq!(
        graph.column_source_delta_rows(),
        1,
        "only the unsealed part's row stays in the delta"
    );
    assert!(
        graph.columnar_serves_batch(ts, &[1]),
        "the folded part answers from the base"
    );
    assert!(
        !graph.columnar_serves_batch(ts, &[5]),
        "the unsealed part still answers from the live tier"
    );
    assert_eq!(base_value(&graph, 0, "k", 0, 1), Some(Value::Int(999)));
    assert_eq!(
        graph.node_prop_at(5, ts, "k").unwrap(),
        Some(Value::Int(555))
    );
    assert_eq!(
        graph.node_prop_at(1, ts, "k").unwrap(),
        Some(Value::Int(999))
    );
    let _ = base;
    graph.recompute_used();
    assert_eq!(graph.used_bytes(), graph.accounted_bytes());

    // The next seal folds what the fault left.
    seal(&graph, ts);
    assert_eq!(graph.column_source_delta_rows(), 0);
}

/// A reader running while the seal rewrites the parts never sees a torn or
/// pre-write value: every read at the cut answers the committed value,
/// whichever side of the swap it lands on.
#[test]
fn delta_seal_concurrent_reader_sees_a_consistent_snapshot() {
    // A wide part makes the seal's rewrite comfortably longer than one
    // reader pass over the first rows.
    let graph = Arc::new(store_on(2048, 4));
    graph.begin_write().unwrap();
    for id in 0..2048 {
        graph
            .set_property_node(id, "k", Value::Int(1000 + id))
            .unwrap();
    }
    graph.commit_write();
    let ts = graph.commit_ts();
    graph.gc_versions();

    let stop = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = {
        let graph = Arc::clone(&graph);
        let stop = Arc::clone(&stop);
        let started = Arc::clone(&started);
        let reads = Arc::clone(&reads);
        std::thread::spawn(move || {
            started.store(true, Ordering::Release);
            while !stop.load(Ordering::Acquire) {
                for id in 0..64 {
                    assert_eq!(
                        graph.node_prop_at(id, ts, "k").unwrap(),
                        Some(Value::Int(1000 + id)),
                        "id {id} read a value other than the committed one"
                    );
                }
                reads.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    while !started.load(Ordering::Acquire) || reads.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    let before = reads.load(Ordering::Acquire);
    graph.seal_column_delta(ts).expect("the seal folds");
    let during = reads.load(Ordering::Acquire) - before;
    stop.store(true, Ordering::Release);
    reader.join().unwrap();

    assert!(
        during > 0,
        "the reader kept reading while the seal rewrote the part"
    );
    assert_eq!(graph.column_source_delta_rows(), 0);
    // Id 63 is part 0's group 15, row 3.
    assert_eq!(base_value(&graph, 0, "k", 15, 3), Some(Value::Int(1063)));
}

/// Rows the source does not hold (created since the restore) have no base
/// chunk to fold into; the seal drops their delta entries all the same, and
/// the live tier keeps answering them.
#[test]
fn delta_seal_drops_created_rows_without_a_base_chunk() {
    let graph = store_on(4, 2);
    graph.begin_write().unwrap();
    let id = graph
        .create_node(
            vec!["Item".into()],
            BTreeMap::from([("k".to_string(), Value::Int(4242))]),
        )
        .unwrap();
    graph.commit_write();
    let ts = graph.commit_ts();
    assert!(
        id as usize >= 4,
        "the created id is above the restored rows"
    );
    assert_eq!(graph.column_source_delta_rows(), 1);
    seal(&graph, ts);
    assert_eq!(graph.column_source_delta_rows(), 0);
    assert_eq!(
        graph.node_prop_at(id, ts, "k").unwrap(),
        Some(Value::Int(4242))
    );
}

/// The delta stays bounded across ten sustained-write checkpoints: each
/// cycle writes 10000 fresh rows — the only write shape whose changed-id set
/// grows without the seal — and the checkpoint's seal empties it, so the
/// delta never carries more than one cycle's ids.
#[test]
fn delta_seal_bounded_across_ten_checkpoints_of_ten_thousand_writes() {
    /// One cycle's changed-id set: 10000 ids, an id plus a stamp per entry.
    const BOUND: u64 = 10000 * (std::mem::size_of::<NodeId>() + std::mem::size_of::<u64>()) as u64;

    let graph = store_on(4, 2);
    for cycle in 0..10 {
        graph.begin_write().unwrap();
        for row in 0..10_000 {
            graph
                .create_node(
                    vec!["Item".into()],
                    BTreeMap::from([("k".to_string(), Value::Int(row))]),
                )
                .unwrap();
        }
        graph.commit_write();
        let ts = graph.commit_ts();
        // Before the checkpoint the delta is this cycle's ids alone — not
        // every id the run ever wrote, which an unsealed delta would hold.
        assert!(
            graph.column_source_delta_rows() == 10_000,
            "cycle {cycle}: the delta holds exactly this cycle's writes"
        );
        assert!(
            graph.column_source_delta_bytes() <= BOUND,
            "cycle {cycle}: the delta exceeded its one-cycle bound"
        );
        graph.gc_versions();
        graph.seal_column_delta(ts).expect("the seal folds");
        assert_eq!(
            graph.column_source_delta_rows(),
            0,
            "cycle {cycle}: the checkpoint's seal drops the cycle's delta"
        );
    }
}
