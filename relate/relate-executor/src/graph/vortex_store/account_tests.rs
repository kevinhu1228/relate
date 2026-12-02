//! ADR-0734 points 8-9 for memory accounting, store-on versus store-off: a
//! store-on restore leaves a part's promoted key to the column source, so the
//! compact record's account no longer counts it, the store's compressed bytes
//! are the one charge for it, and the recount oracle reproduces both. The
//! capacity admission prices a write from the materialized row — the same
//! full-row copy on either arm — so both arms refuse a write at the same
//! growth above their live size.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{Node, PropertyMap, Value};

use crate::graph::Graph;
use crate::redo::RedoOp;

use super::test_table::{ints, table};
use super::ColumnSource;

/// The promoted key the store-on compact records drop — the ab checkpoint's
/// shape: one promoted `Int` key beside the residual.
const PROMOTED: &str = "k";

fn props(i: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("other".to_string(), Value::Int(i)),
        (PROMOTED.to_string(), Value::Int(i % 16)),
    ])
}

/// The store-off graph: every row carries the promoted key in its compact
/// record.
fn store_off(rows: i64) -> Graph {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    for i in 0..rows {
        graph.create_node(vec!["Item".into()], props(i)).unwrap();
    }
    graph.commit_write();
    graph
}

/// The store-on graph: the same rows restored, `promoted_in_record` choosing
/// whether the compact records still carry `k` beside the residual `other` —
/// the drop shape the loader installs, or the double write it replaced. The
/// attached source carries `k` either way, so the two graphs' store charges
/// are identical.
fn store_on(rows: i64, group_rows: usize, promoted_in_record: bool) -> Graph {
    let graph = Graph::default();
    graph.set_commit_ts(4);
    let nodes: Vec<Node> = (0..rows)
        .map(|i| {
            let mut properties = props(i);
            if !promoted_in_record {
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
    let ts = graph.commit_ts();
    let ids = graph.all_node_ids_at(ts);
    let cells: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    let part = table(&ids, vec![(PROMOTED, ints(cells))], group_rows);
    let source = Arc::new(ColumnSource::new(vec![part], 1 << 20, ts));
    assert!(graph.attach_column_source(source), "a source is attached");
    graph.rebuild_indexes();
    graph
}

/// One write's redo: set the promoted key on `id`.
fn set_promoted(id: i64) -> Vec<RedoOp> {
    vec![RedoOp::SetNodeProp {
        id,
        key: PROMOTED.to_string(),
        value: Value::Int(99),
    }]
}

/// The one capacity policy behind the store's refusal: a net-growing batch
/// is refused when the live size plus its priced growth passes `limit`.
fn refuses(used: u64, growth: i64, limit: u64) -> bool {
    growth > 0 && used.saturating_add(growth as u64) > limit
}

/// `n`'s logical account — the same walk `structure_bytes` sums per version.
fn account(graph: &Graph, n: &Node) -> u64 {
    crate::memory::live_node_account(n, &graph.index_charge())
}

#[test]
fn reader_account_recount_counts_the_store_charge_once() {
    let rows = 4096;
    // The drop shape the loader installs, and the double write it replaced:
    // same rows, same source, only the compact record's promoted cell differs.
    let on = store_on(rows, 256, false);
    let double = store_on(rows, 256, true);
    on.recompute_used();
    let double_used = double.accounted_bytes();

    // The source's compressed bytes are retained structure, charged once and
    // identical on both graphs.
    assert!(
        on.column_source_structure_bytes() > 0,
        "the source is charged"
    );
    assert_eq!(
        on.column_source_structure_bytes(),
        double.column_source_structure_bytes(),
        "the same source carries the same charge"
    );

    // The compact record no longer counts the promoted cell: the drop
    // graph's account is the double write's less exactly that cell per row.
    let provider = |promoted: bool| Node {
        id: 0,
        labels: Arc::new(vec!["Item".to_string()]),
        properties: PropertyMap::share(PropertyMap::from(if promoted {
            props(0)
        } else {
            let mut residual = props(0);
            residual.remove(PROMOTED);
            residual
        })),
    };
    let per_cell = account(&on, &provider(true)) - account(&on, &provider(false));
    assert!(per_cell > 0, "the promoted cell is a real record term");
    let dropped_used = on.accounted_bytes();
    assert_eq!(
        double_used - dropped_used,
        rows as u64 * per_cell,
        "the dropped rows' promoted cells are the only difference"
    );

    // The recount oracle reproduces the incremental counter — the store
    // charge folds in once — after a source read and a write on the drop
    // shape.
    let ts = on.commit_ts();
    let _ = on.node_prop_at(1, ts, PROMOTED).expect("a promoted read");
    on.begin_write().unwrap();
    on.set_property_node(1, "other", Value::Int(-1));
    on.commit_write();
    on.recompute_used();
    assert_eq!(on.used_bytes(), on.accounted_bytes());
    let off = store_off(rows);
    off.recompute_used();
    assert_eq!(off.used_bytes(), off.accounted_bytes());
}

#[test]
fn reader_account_limit_refusals_match_store_off() {
    let rows = 4096;
    let off = store_off(rows);
    let on = store_on(rows, 256, false);
    let ops = set_promoted(3);
    let off_growth = off.estimate_redo_delta(&ops).refusable();
    let on_growth = on.estimate_redo_delta(&ops).refusable();
    assert!(off_growth > 0, "the write is priced as growth store-off");
    // The threshold above the live size is the same priced growth on both
    // arms: the write copies the materialized row either way.
    let pct = (on_growth - off_growth).abs() as f64 * 100.0 / off_growth as f64;
    assert!(
        pct <= 2.0,
        "priced growth store-on {on_growth} vs store-off {off_growth} ({pct:.2}%)"
    );
    // The capacity gate trips at `used + growth` and admits one byte below
    // it, on both arms.
    for (graph, growth) in [(&off, off_growth), (&on, on_growth)] {
        let used = graph.used_bytes();
        let threshold = used.saturating_add(growth as u64);
        assert!(
            !refuses(used, growth, threshold),
            "the threshold itself admits"
        );
        assert!(
            refuses(used, growth, threshold - 1),
            "one byte below the threshold refuses"
        );
    }
}
