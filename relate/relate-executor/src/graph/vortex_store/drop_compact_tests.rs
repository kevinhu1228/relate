//! ADR-0734 point 8's hard error: after the loader drops a part's promoted
//! keys from the compact records, a column-source decode failure must surface
//! as a typed storage error, never as an absent value — there is no compact
//! record left to fall back to, and a decline would silently answer every
//! read of that key null. The failure is injected as a corrupt chunk
//! (`with_column_decode_fault`).

use std::collections::BTreeMap;

use relate_core::{Error, Value};
use relate_engine_api::GraphExport;
use relate_names::{NamedToken, SmallName, Token};

use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::test_table::{ints, store_on as on_fixture};
use super::with_column_decode_fault;

fn named(key: &str) -> NamedToken {
    (SmallName::from_name(key), Token::Unresolved)
}

/// A store-on restore's population: the compact records hold the residual
/// `other` key alone, and the attached column source carries the promoted
/// `k` for the same ids.
fn store_on(rows: i64) -> Graph {
    let props = |i: i64| {
        BTreeMap::from([
            ("other".to_string(), Value::Int(i * 7)),
            ("k".to_string(), Value::Int(i % 16)),
        ])
    };
    let k: Vec<Option<i64>> = (0..rows).map(|i| Some(i % 16)).collect();
    on_fixture(rows, 4, props, vec![("k", ints(k))], true)
}

#[test]
fn drop_compact_decode_error_is_a_storage_error_not_an_absent_value() {
    let graph = store_on(16);
    let ts = graph.commit_ts();
    let ids = graph.all_node_ids_at(ts);
    assert_eq!(ids.len(), 16);
    let view = ExecGraph::read_at(&graph, ts);
    let mut out = vec![None; ids.len()];

    let error = with_column_decode_fault(|| view.node_prop_batch(&ids, &named("k"), &mut out))
        .expect_err("a corrupt chunk is a hard error, never an absent value");
    assert!(matches!(error, Error::Storage(_)), "{error}");
    assert!(error.to_string().contains("corrupt chunk"), "{error}");
    assert!(
        out.iter().all(Option::is_none),
        "the failed read answered no value"
    );
}

/// The point read — `node_prop_at`, the single-key arm `prop_for_version`
/// serves — is the same hard error: after the drop the promoted key lives
/// only in the column source, so a corrupt chunk must return a typed
/// storage error, never `None` (an absent value).
#[test]
fn drop_compact_decode_error_is_a_storage_error_on_the_point_read() {
    let graph = store_on(16);
    let ts = graph.commit_ts();
    let error = with_column_decode_fault(|| graph.node_prop_at(0, ts, "k"))
        .expect_err("a corrupt chunk is a hard error on the point read, never absent");
    assert!(matches!(error, Error::Storage(_)), "{error}");
    assert!(error.to_string().contains("corrupt chunk"), "{error}");
}

/// The whole-node materialization — `node_at`, the read export and the
/// checkpoint writer take — is the same hard error: after the drop the
/// promoted keys exist only in the column source, so a corrupt chunk must
/// surface as a typed storage error, never a node with the keys silently
/// missing.
#[test]
fn drop_compact_decode_error_is_a_storage_error_on_the_node_read() {
    let graph = store_on(16);
    let ts = graph.commit_ts();
    let error = with_column_decode_fault(|| graph.node_at(0, ts))
        .expect_err("a corrupt chunk is a hard error on the whole-node read");
    assert!(matches!(error, Error::Storage(_)), "{error}");
    assert!(error.to_string().contains("corrupt chunk"), "{error}");
}

/// The [`GraphExport::node_at`] surface the checkpoint writer and export read
/// is the same hard error, never a node whose promoted keys answer absent.
#[test]
fn drop_compact_decode_error_is_a_storage_error_on_the_export_read() {
    let graph = store_on(16);
    let ts = graph.commit_ts();
    let error = with_column_decode_fault(|| GraphExport::node_at(&graph, 0, ts))
        .expect_err("a corrupt chunk is a hard error on the export read");
    assert!(matches!(error, Error::Storage(_)), "{error}");
    assert!(error.to_string().contains("corrupt chunk"), "{error}");
}

/// A write's copy-on-write merges the promoted row from the source before
/// the edit; a decode failure there is a hard error too — the write must not
/// tombstone a promoted key it could not read.
#[test]
fn drop_compact_decode_error_is_a_storage_error_on_the_write_copy() {
    let graph = store_on(16);
    graph.begin_write().unwrap();
    let error = with_column_decode_fault(|| graph.cow_node(0))
        .expect_err("a corrupt chunk is a hard error on the write copy");
    graph.abort_write().unwrap();
    assert!(matches!(error, Error::Storage(_)), "{error}");
    assert!(error.to_string().contains("corrupt chunk"), "{error}");
}

/// Every `.rs` file under `dir`, test modules excluded.
fn executor_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read the executor source dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            executor_sources(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !name.contains("tests") && !path.components().any(|c| c.as_os_str() == "tests") {
                out.push(path);
            }
        }
    }
}

/// A promoted-key read answers a typed error, never an absent value
/// (ADR-0734 point 8): no executor source flattens a node property read's
/// `Result` away with `.ok().flatten()`. The scan covers the read names
/// every promoted read goes through, so a new caller that swallows a decode
/// failure fails here rather than in a later review.
#[test]
fn no_promoted_read_swallows_a_decode_failure() {
    const READS: [&str; 4] = [
        "node_prop(",
        "node_prop_resolved(",
        "node_prop_id_at(",
        "promoted_",
    ];
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    executor_sources(&src, &mut files);
    assert!(files.len() > 100, "the scan must see the executor sources");
    let mut hits = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).expect("read a source file");
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !line.contains(".ok()") {
                continue;
            }
            // the read and its `.ok().flatten()` may sit on adjacent lines
            let window = lines[i.saturating_sub(2)..=i].join(" ");
            let swallows = window.contains(".ok().flatten()") || window.contains(".ok()\n");
            let flattened = lines
                .get(i + 1)
                .is_some_and(|n| n.trim_start().starts_with(".flatten()"));
            if (swallows || flattened) && READS.iter().any(|read| window.contains(read)) {
                hits.push(format!("{}:{}", file.display(), i + 1));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a promoted read swallows a decode failure: {hits:?}"
    );
}
