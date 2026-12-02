//! Column-source tests: per-group id ranges, typed decoded columns and
//! stats-seeded zones, per-part `carries`, the bounded decode cache's charge
//! into `structure_bytes`, and the peak-bytes independence from column
//! length.

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{NodeId, Value};
use relate_names::{NamedToken, SmallName, Token};

use crate::exec::batch::{take_batch_engagements, with_batch_disabled};
use crate::exec::chunk::Column;
use crate::exec::test_support::{
    exec_autocommit, profiled, profiled_params, same_rows, served, try_exec_cypher,
};
use crate::graph::Graph;
use crate::metrics::KernelRung;
use crate::overlay::ExecGraph;

use super::super::row_group::{Cells, GroupZone, InputColumn, PromotedKind, RowGroupTable};
use super::{take_group_id_decodes, take_zone_decodes, ColumnSource};

fn s(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn int_col(name: &str, values: Vec<Option<i64>>) -> InputColumn {
    InputColumn {
        name: name.into(),
        cells: Cells::Int(values),
    }
}

fn float_col(name: &str, values: Vec<Option<f64>>) -> InputColumn {
    InputColumn {
        name: name.into(),
        cells: Cells::Float(values),
    }
}

fn text_col(name: &str, values: Vec<Option<String>>) -> InputColumn {
    InputColumn {
        name: name.into(),
        cells: Cells::Str(values),
    }
}

fn bool_col(name: &str, values: Vec<Option<bool>>) -> InputColumn {
    InputColumn {
        name: name.into(),
        cells: Cells::Bool(values),
    }
}

/// The decoded column's values in row order (`Value::Null` for absent).
fn values(column: &Column) -> Vec<Value> {
    (0..column.len()).map(|row| column.value_at(row)).collect()
}

fn int(value: i64) -> Option<Value> {
    Some(Value::Int(value))
}

/// Ten ids with gaps; G = 4 gives groups of 4, 4 and 2 rows, one column per
/// promoted type.
fn sample_table() -> RowGroupTable {
    RowGroupTable::write(
        &[2, 3, 7, 8, 20, 21, 22, 40, 41, 100],
        &[
            int_col(
                "age",
                vec![
                    Some(1),
                    None,
                    Some(3),
                    Some(4),
                    None,
                    Some(6),
                    Some(7),
                    Some(8),
                    None,
                    Some(10),
                ],
            ),
            text_col(
                "name",
                vec![
                    s("a"),
                    s("b"),
                    None,
                    s("d"),
                    s("e"),
                    s("f"),
                    None,
                    s("h"),
                    s("i"),
                    s("j"),
                ],
            ),
            float_col(
                "score",
                vec![
                    Some(0.5),
                    Some(1.5),
                    None,
                    Some(3.5),
                    Some(4.5),
                    None,
                    Some(6.5),
                    Some(7.5),
                    Some(8.5),
                    Some(9.5),
                ],
            ),
            bool_col(
                "ok",
                vec![
                    Some(true),
                    Some(false),
                    Some(true),
                    None,
                    Some(true),
                    Some(false),
                    Some(true),
                    Some(false),
                    None,
                    Some(true),
                ],
            ),
        ],
        4,
    )
    .expect("write")
}

/// A one-column part of `rows` Int values, `group_rows` rows per group.
fn int_part(rows: usize, group_rows: usize) -> RowGroupTable {
    let ids: Vec<i64> = (0..rows as i64).collect();
    let cells: Vec<Option<i64>> = (0..rows as i64).map(Some).collect();
    RowGroupTable::write(&ids, &[int_col("v", cells)], group_rows).expect("write")
}

/// One decoded Int group's retained bytes — the budget that holds exactly
/// one group, so eviction is exercised on every further read.
fn one_group_bytes() -> u64 {
    let probe = ColumnSource::new(vec![int_part(8, 4)], u64::MAX, 0);
    let _ = probe.column(0, "v", 0).expect("decode").expect("carried");
    let bytes = probe.cache_bytes();
    assert!(bytes > 0, "the probe decoded a group into the cache");
    bytes
}

#[test]
fn column_source_serves_group_ranges_columns_and_zones() {
    let source = ColumnSource::new(vec![sample_table()], 1 << 20, 0);
    assert_eq!(source.parts(), 1);

    let groups = source.groups(0).expect("part 0");
    assert_eq!(groups.len(), 3);
    assert_eq!(
        (groups[0].id_min, groups[0].id_max, groups[0].rows),
        (2, 8, 4)
    );
    assert_eq!(
        (groups[1].id_min, groups[1].id_max, groups[1].rows),
        (20, 40, 4)
    );
    assert_eq!(
        (groups[2].id_min, groups[2].id_max, groups[2].rows),
        (41, 100, 2)
    );

    // Int: the zone comes from the file's statistics, per group.
    assert_eq!(
        source.zone(0, "age", 0).expect("zone").expect("carried"),
        GroupZone {
            min: int(1),
            max: int(4),
            null_count: 1,
        }
    );
    assert_eq!(
        source.zone(0, "age", 2).expect("zone").expect("carried"),
        GroupZone {
            min: int(10),
            max: int(10),
            null_count: 1,
        }
    );
    // Utf8 (bounded string bounds), Float, Bool.
    assert_eq!(
        source.zone(0, "name", 0).expect("zone").expect("carried"),
        GroupZone {
            min: Some(Value::String(Arc::from("a"))),
            max: Some(Value::String(Arc::from("d"))),
            null_count: 1,
        }
    );
    assert_eq!(
        source.zone(0, "name", 2).expect("zone").expect("carried"),
        GroupZone {
            min: Some(Value::String(Arc::from("i"))),
            max: Some(Value::String(Arc::from("j"))),
            null_count: 0,
        }
    );
    assert_eq!(
        source.zone(0, "score", 0).expect("zone").expect("carried"),
        GroupZone {
            min: Some(Value::Float(0.5)),
            max: Some(Value::Float(3.5)),
            null_count: 1,
        }
    );
    assert_eq!(
        source.zone(0, "ok", 0).expect("zone").expect("carried"),
        GroupZone {
            min: Some(Value::Bool(false)),
            max: Some(Value::Bool(true)),
            null_count: 1,
        }
    );

    // The decoded group is the group's slice, nulls included, and its zone
    // was seeded from the statistics (not folded — the same answer here).
    let age = source
        .column(0, "age", 0)
        .expect("decode")
        .expect("carried");
    assert_eq!(
        values(&age),
        vec![Value::Int(1), Value::Null, Value::Int(3), Value::Int(4)]
    );
    let (min, max) = age.zone().min_max().expect("typed zone");
    assert_eq!((min, max), (&Value::Int(1), &Value::Int(4)));
    assert!(age.zone().null_present());
    assert_eq!(
        values(
            &source
                .column(0, "age", 2)
                .expect("decode")
                .expect("carried")
        ),
        vec![Value::Null, Value::Int(10)]
    );
}

#[test]
fn column_source_carries_are_per_part() {
    let int_table = RowGroupTable::write(
        &[1, 2, 3],
        &[int_col("x", vec![Some(1), Some(2), Some(3)])],
        2,
    )
    .expect("write");
    let float_table = RowGroupTable::write(
        &[10, 11, 12],
        &[float_col("x", vec![Some(1.0), Some(2.5), Some(3.5)])],
        2,
    )
    .expect("write");
    // A part where `x` is residual (not a promoted column at all).
    let residual_table =
        RowGroupTable::write(&[20, 21], &[int_col("y", vec![Some(1), Some(2)])], 2).expect("write");

    let source = ColumnSource::new(vec![int_table, float_table, residual_table], 1 << 20, 0);

    assert_eq!(source.carries(0, "x"), Some(PromotedKind::Int));
    assert_eq!(source.carries(1, "x"), Some(PromotedKind::Float));
    assert_eq!(source.carries(2, "x"), None);

    assert_eq!(
        values(&source.column(0, "x", 0).expect("decode").expect("carried")),
        vec![Value::Int(1), Value::Int(2)]
    );
    assert_eq!(
        values(&source.column(1, "x", 0).expect("decode").expect("carried")),
        vec![Value::Float(1.0), Value::Float(2.5)]
    );
    assert!(source.column(2, "x", 0).expect("decode").is_none());

    // The zone follows each part's own type.
    assert_eq!(
        source.zone(0, "x", 0).expect("zone").expect("carried").min,
        int(1)
    );
    assert_eq!(
        source.zone(1, "x", 0).expect("zone").expect("carried").min,
        Some(Value::Float(1.0))
    );
    assert!(source.zone(2, "x", 0).expect("zone").is_none());
}

#[test]
fn column_source_cache_never_exceeds_its_budget() {
    let budget = one_group_bytes();
    let source = ColumnSource::new(vec![int_part(64, 4)], budget, 0);
    let groups = source.groups(0).expect("part 0").len();
    assert_eq!(groups, 16);
    for group in 0..groups {
        let _ = source
            .column(0, "v", group)
            .expect("decode")
            .expect("carried");
        assert!(
            source.cache_bytes() <= budget,
            "group {group} left {} bytes over a {budget}-byte budget",
            source.cache_bytes()
        );
    }
    // A group is retained, so the bound is a real bound and not vacuous.
    assert!(source.cache_bytes() > 0);
}

#[test]
fn column_source_peak_decoded_bytes_are_independent_of_column_length() {
    let budget = one_group_bytes();

    let short = ColumnSource::new(vec![int_part(8, 4)], budget, 0);
    for group in 0..short.groups(0).expect("part 0").len() {
        let _ = short
            .column(0, "v", group)
            .expect("decode")
            .expect("carried");
    }

    let long = ColumnSource::new(vec![int_part(4096, 4)], budget, 0);
    let groups = long.groups(0).expect("part 0").len();
    assert_eq!(groups, 1024);
    for group in 0..groups {
        let _ = long
            .column(0, "v", group)
            .expect("decode")
            .expect("carried");
    }

    assert_eq!(
        short.peak_bytes(),
        long.peak_bytes(),
        "peak decoded bytes track one group, whatever the column length"
    );
    assert_eq!(long.peak_bytes(), budget);
}

#[test]
fn column_source_charge_is_counted_in_structure_bytes() {
    let table = RowGroupTable::write(
        &[1, 2, 3, 4],
        &[int_col("v", vec![Some(1), Some(2), Some(3), Some(4)])],
        2,
    )
    .expect("write");
    let compressed = table.file_bytes();
    assert!(compressed > 0);
    let source = Arc::new(ColumnSource::new(vec![table], 1 << 20, 0));
    let _ = source.column(0, "v", 0).expect("decode").expect("carried");
    let cache = source.cache_bytes();
    assert!(cache > 0, "the read decoded a group into the cache");
    assert!(
        source.zone_cache_bytes() > 0,
        "the same read decoded the key's zone vector into the metadata cache"
    );
    let charged = compressed + source.decoded_bytes();
    assert_eq!(source.structure_bytes(), charged);

    let graph = Graph::default();
    let before_used = graph.used_bytes();
    let before_structure = graph.structure_bytes();
    assert!(graph.attach_column_source(Arc::clone(&source)));
    assert_eq!(
        graph.used_bytes() - before_used,
        charged,
        "attach charges the source"
    );
    graph.recompute_used();
    assert_eq!(
        graph.used_bytes() - before_used,
        charged,
        "the recount oracle reproduces the charge"
    );
    assert_eq!(
        graph.structure_bytes() - before_structure,
        charged,
        "structure_bytes counts the compressed chunks plus the cache"
    );
}

/// The zone vector and the group id lists are decoded once and cached: a
/// 100-group part scanned in ten batches, the batches repeated three times,
/// reads the key's zone table once and each group's id column once, and both
/// metadata caches are counted in the source's charge.
#[test]
fn zone_cache_decodes_each_zone_table_and_group_id_list_once() {
    let table = int_part(400, 4);
    let compressed = table.file_bytes();
    let source = ColumnSource::new(vec![table], 1 << 20, 0);
    assert_eq!(source.groups(0).expect("part 0").len(), 100);
    let ids: Vec<NodeId> = (0..400).collect();
    let batches: Vec<&[NodeId]> = ids.chunks(40).collect();

    let _ = take_zone_decodes();
    let _ = take_group_id_decodes();

    for _ in 0..3 {
        for batch in &batches {
            let groups = source.zone_groups(batch, &["v"]).expect("zones");
            assert_eq!(groups.len(), 10, "a batch touches ten groups");
            let mut out = vec![None; batch.len()];
            let uncovered = source.read_into(batch, "v", &mut out).expect("read");
            assert!(uncovered.is_empty(), "a full part is fully covered");
        }
    }

    assert_eq!(take_zone_decodes(), 1, "one zone vector per (part, key)");
    assert_eq!(
        take_group_id_decodes(),
        100,
        "one id list per row group, however often the batches repeat"
    );
    assert!(source.zone_cache_bytes() > 0, "the zone vector is retained");
    assert!(
        source.group_id_cache_bytes() > 0,
        "the group id lists are retained"
    );
    assert_eq!(
        source.structure_bytes(),
        compressed + source.decoded_bytes(),
        "the metadata caches are counted in the source's charge"
    );
}

// ---- Columnar reads (ADR-0734 point 3) ---------------------------------

/// A plan-shaped token for `key` (resolved by name, as a plan would carry).
fn named(key: &str) -> NamedToken {
    (SmallName::from_name(key), Token::Unresolved)
}

/// One input column of a part from a graph's compact values for `key`,
/// typed by the first non-null value (the tests use one kind per key).
pub(super) fn graph_column(key: &str, values: Vec<Option<Value>>) -> InputColumn {
    let kind = values.iter().flatten().next().map(|value| match value {
        Value::Int(_) => 0,
        Value::String(_) => 1,
        Value::Bool(_) => 2,
        Value::Float(_) => 3,
        _ => 0,
    });
    let cells = match kind {
        Some(1) => Cells::Str(
            values
                .into_iter()
                .map(|cell| match cell {
                    Some(Value::String(text)) => Some(text.to_string()),
                    _ => None,
                })
                .collect(),
        ),
        Some(2) => Cells::Bool(
            values
                .into_iter()
                .map(|cell| match cell {
                    Some(Value::Bool(flag)) => Some(flag),
                    _ => None,
                })
                .collect(),
        ),
        Some(3) => Cells::Float(
            values
                .into_iter()
                .map(|cell| match cell {
                    Some(Value::Float(float)) => Some(float),
                    _ => None,
                })
                .collect(),
        ),
        _ => Cells::Int(
            values
                .into_iter()
                .map(|cell| match cell {
                    Some(Value::Int(int)) => Some(int),
                    _ => None,
                })
                .collect(),
        ),
    };
    InputColumn {
        name: key.to_string(),
        cells,
    }
}

/// A column source over `g` for `key`: the live ids split into `parts`
/// contiguous id windows (each its own part, with the id gaps the graph's
/// deletes left), every part's column read from the compact records so the
/// source and the records hold the same values.
pub(super) fn source_from_graph(
    g: &Graph,
    key: &str,
    parts: usize,
    group_rows: usize,
) -> Arc<ColumnSource> {
    source_from_graph_keys(g, &[key], parts, group_rows)
}

/// [`source_from_graph`] over several keys: every part carries one column per
/// key, in `keys` order — the multi-key source the two-property zone tests
/// and the grouped fold's key-plus-aggregate tests read.
pub(super) fn source_from_graph_keys(
    g: &Graph,
    keys: &[&str],
    parts: usize,
    group_rows: usize,
) -> Arc<ColumnSource> {
    let ts = g.commit_ts();
    let ids = g.all_node_ids_at(ts);
    let mut tables = Vec::new();
    let mut start = 0;
    for part in 0..parts {
        let remaining_parts = parts - part;
        let end = if remaining_parts == 1 {
            ids.len()
        } else {
            start + (ids.len() - start) / remaining_parts
        };
        let slice = &ids[start..end];
        start = end;
        let columns: Vec<InputColumn> = keys
            .iter()
            .map(|&key| {
                graph_column(
                    key,
                    slice
                        .iter()
                        .map(|&id| g.node_prop_at(id, ts, key))
                        .collect(),
                )
            })
            .collect();
        tables.push(RowGroupTable::write(slice, &columns, group_rows).expect("write part"));
    }
    Arc::new(ColumnSource::new(tables, 1 << 20, ts))
}

/// `count` deterministic, unsorted ids in `0..modulus`, repeats included — a
/// fetch-after-expand's id shape, holes (deleted ids) among them.
fn scattered_ids(count: usize, modulus: i64) -> Vec<NodeId> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    (0..count)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) % modulus as u64) as NodeId
        })
        .collect()
}

/// 64 labelled nodes `k = i`, every fifth (past the first) deleted so the
/// live id space has gaps, a label the queries scan.
fn gapped_population() -> Graph {
    let g = Graph::default();
    let mut create = String::from("CREATE ");
    for i in 0..64 {
        if i > 0 {
            create.push_str(", ");
        }
        create.push_str(&format!("(:T {{k: {i}}})"));
    }
    exec_autocommit(&g, &create).unwrap();
    exec_autocommit(&g, "MATCH (t:T) WHERE t.k > 0 AND t.k % 5 = 0 DELETE t").unwrap();
    g
}

/// The group-aware batched read answers the compact records for every id,
/// over random unsorted ids (duplicates and deleted holes among them) drawn
/// in more than one 1024-id chunk, across two parts with their own id gaps.
#[test]
fn columnar_read_batch_matches_the_compact_records_over_two_gapped_parts() {
    let g = gapped_population();
    let ts = g.commit_ts();
    let source = source_from_graph(&g, "k", 2, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let view = ExecGraph::read_at(&g, ts);
    let key = named("k");

    let ids = scattered_ids(2200, 64);
    let mut compared = 0usize;
    for chunk in ids.chunks(1024) {
        let mut out = vec![None; chunk.len()];
        view.node_prop_batch(chunk, &key, &mut out);
        for (index, &id) in chunk.iter().enumerate() {
            assert_eq!(
                out[index],
                g.node_prop_at(id, ts, "k"),
                "id {id} at position {index}"
            );
            compared += 1;
        }
    }
    assert!(compared > 1024, "more than one chunk was compared");
    assert!(
        source.cache_bytes() > 0,
        "the read decoded groups through the source"
    );
}

/// The scatter is per position, not per value: a string column with unsorted
/// ids and a repeat answers the compact records at every position.
#[test]
fn columnar_read_batch_scatters_an_unsorted_string_column() {
    let g = Graph::default();
    let mut create = String::from("CREATE ");
    for i in 0..12 {
        if i > 0 {
            create.push_str(", ");
        }
        create.push_str(&format!("(:N {{name: 'n{i}'}})"));
    }
    exec_autocommit(&g, &create).unwrap();
    let ts = g.commit_ts();
    let source = source_from_graph(&g, "name", 2, 3);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let view = ExecGraph::read_at(&g, ts);
    let key = named("name");

    let ids: Vec<NodeId> = vec![7, 2, 11, 2, 0, 9, 5, 11];
    let mut out = vec![None; ids.len()];
    view.node_prop_batch(&ids, &key, &mut out);
    let want: Vec<Option<Value>> = ids
        .iter()
        .map(|&id| g.node_prop_at(id, ts, "name"))
        .collect();
    assert_eq!(out, want);
    assert_eq!(out[1], out[3], "the repeated id answers the same value");
}

/// An overlay write shadows the base tier for the statement: with a source
/// holding the committed value, a scratch write's value is what the batched
/// read answers, and a scratch delete answers absent.
#[test]
fn columnar_read_overlay_write_and_delete_shadow_the_source() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE (:T {k: 1}), (:T {k: 2}), (:T {k: 3})").unwrap();
    let ts = g.commit_ts();
    let source = source_from_graph(&g, "k", 1, 2);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let key = named("k");
    let id = g.all_node_ids_at(ts)[1];

    // The read view answers the source's committed value.
    let mut out = vec![None];
    ExecGraph::read_at(&g, ts).node_prop_batch(&[id], &key, &mut out);
    assert_eq!(out[0], g.node_prop_at(id, ts, "k"));

    // A write view's scratch shadows the base tier: the written value, then
    // absent after a delete.
    let scratch = crate::exec::test_support::write_scratch(&g);
    let view = ExecGraph::write(&g, &scratch);
    view.set_property_node(id, "k", Value::Int(99));
    let mut written = vec![None];
    view.node_prop_batch(&[id], &key, &mut written);
    assert_eq!(
        written[0],
        Some(Value::Int(99)),
        "the write shadows the source"
    );
    view.delete_node(id, false).unwrap();
    let mut deleted = vec![None];
    view.node_prop_batch(&[id], &key, &mut deleted);
    assert_eq!(deleted[0], None, "the delete shadows the source");
}

/// The scan's chunk column is built from the decoded groups' statistics, so
/// its zone bounds the whole touched groups, not the batch's own fold: a
/// batch of `[2, 4]` (values 20, 40) carries the groups' `10..40`, where a
/// fold over the batch would say `20..40`.
#[test]
fn columnar_read_chunk_column_zone_comes_from_group_stats() {
    let table = RowGroupTable::write(
        &[1, 2, 3, 4],
        &[int_col("k", vec![Some(10), Some(20), Some(30), Some(40)])],
        2,
    )
    .expect("write");
    let source = ColumnSource::new(vec![table], 1 << 20, 0);
    let column = source
        .chunk_column(&[2, 4], "k")
        .expect("decode")
        .expect("covered");
    assert_eq!(values(&column), vec![Value::Int(20), Value::Int(40)]);
    let (min, max) = column.zone().min_max().expect("stats bounds");
    assert_eq!(
        (min, max),
        (&Value::Int(10), &Value::Int(40)),
        "the zone is the touched groups' statistics, not the batch's fold"
    );
}

/// The batch chain builds the scan chunk from the source's decoded groups and
/// answers the per-row path's result (the compact records): a differential
/// over a `WHERE` the chain's scratch column serves, with the source's cache
/// proving the groups were decoded.
#[test]
fn columnar_read_scan_chunk_matches_the_compact_build() {
    let g = Graph::default();
    let mut create = String::from("CREATE ");
    for i in 0..80 {
        if i > 0 {
            create.push_str(", ");
        }
        create.push_str(&format!("(:T {{k: {i}}})"));
    }
    exec_autocommit(&g, &create).unwrap();
    let source = source_from_graph(&g, "k", 2, 4);
    assert!(g.attach_column_source(Arc::clone(&source)));
    let cypher = "MATCH (t:T) WHERE t.k > 20 AND t.k < 60 RETURN count(t)";

    let batched = try_exec_cypher(&g, cypher).unwrap();
    assert_eq!(take_batch_engagements(), 1, "the batch chain took the scan");
    let per_row = with_batch_disabled(|| try_exec_cypher(&g, cypher)).unwrap();
    assert_eq!(
        batched.rows, per_row.rows,
        "the columnar scan matches the records"
    );
    assert!(
        source.cache_bytes() > 0,
        "the scan decoded groups through the source"
    );
}

// ---- Zone pruning (ADR-0734 point 4) -----------------------------------

/// `n` `:S` nodes on the middle of an `:Anchor -R-> :S -R2-> :End` chain:
/// `k = i` (`None` for a null cell), `j = n - 1 - i` (the mirrored second
/// key), `id = i`. Ids are creation order, so a sorted `k` slice sits in
/// ascending id groups. Every predicate below names `b`, the chain's middle
/// node — always a hop target, never a plan start, so the hop filter (not the
/// pre-admitting scan segment) runs it.
pub(super) fn chain_graph(k: &[Option<i64>]) -> Graph {
    let g = Graph::default();
    let n = k.len();
    let mut create = String::from("CREATE ");
    for (i, value) in k.iter().enumerate() {
        if i > 0 {
            create.push_str(", ");
        }
        let j = (n - 1 - i) as i64;
        match value {
            Some(v) => create.push_str(&format!("(:S {{id: {i}, k: {v}, j: {j}}})")),
            None => create.push_str(&format!("(:S {{id: {i}, j: {j}}})")),
        }
    }
    exec_autocommit(&g, &create).unwrap();
    exec_autocommit(&g, "CREATE (:Anchor), (:End)").unwrap();
    exec_autocommit(&g, "MATCH (a:Anchor), (s:S) CREATE (a)-[:R]->(s)").unwrap();
    exec_autocommit(&g, "MATCH (s:S), (c:End) CREATE (s)-[:R2]->(c)").unwrap();
    g
}

/// `0..n` as present `k` cells — the clustered (sorted) fixture.
pub(super) fn clustered(n: usize) -> Vec<Option<i64>> {
    (0..n as i64).map(Some).collect()
}

/// The `MATCH` clause's recorded `(operator, zone skips)` — the rung that
/// served the clause and the row groups its filter provably skipped. The
/// `LIMIT` keeps the sink projection off the clause, so the chain kernel (not
/// the walker) serves it.
fn operator_and_skips(
    g: &Graph,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> (Option<KernelRung>, u64) {
    let records = profiled_params(g, cypher, params);
    let record = served(&records);
    (record.kernel, record.batch.zone_skips)
}

/// The perturbation matrix (ADR-0734 point 4): each pair of logically
/// equivalent predicate spellings — inline property map vs clause `WHERE`,
/// `OR` vs its `NOT`/`AND` De Morgan twin, `NOT` vs the complementary
/// comparison, a mirrored comparison, a two-property predicate and its
/// mirrored twin, and `$param` vs literal — lands on the same operator and the
/// same groups-skipped count, and each form prunes at least one group.
#[test]
fn zone_prune_equivalent_forms_share_the_operator_and_skip_count() {
    let g = chain_graph(&clustered(400));
    assert!(g.attach_column_source(source_from_graph_keys(&g, &["k", "j"], 1, 4)));
    let empty = BTreeMap::new();

    let pairs: &[(&str, &str)] = &[
        (
            "MATCH (a:Anchor)-[:R]->(b:S {k: 200})-[:R2]->(c:End) RETURN b.k LIMIT 100000",
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k = 200 RETURN b.k LIMIT 100000",
        ),
        (
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k < 10 OR b.k > 390 RETURN b.k LIMIT 100000",
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE NOT (b.k >= 10 AND b.k <= 390) RETURN b.k LIMIT 100000",
        ),
        (
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE NOT (b.k < 390) RETURN b.k LIMIT 100000",
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k >= 390 RETURN b.k LIMIT 100000",
        ),
        (
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE 200 < b.k RETURN b.k LIMIT 100000",
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k > 200 RETURN b.k LIMIT 100000",
        ),
        (
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k > b.j RETURN b.k LIMIT 100000",
            "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.j < b.k RETURN b.k LIMIT 100000",
        ),
    ];
    for (left, right) in pairs {
        let lhs = operator_and_skips(&g, left, &empty);
        let rhs = operator_and_skips(&g, right, &empty);
        assert_eq!(lhs.0, Some(KernelRung::Chain { hops: 2 }), "{left}");
        assert_eq!(lhs.0, rhs.0, "operator diverges: {left} vs {right}");
        assert_eq!(lhs.1, rhs.1, "skip count diverges: {left} vs {right}");
        assert!(lhs.1 > 0, "the form prunes groups: {left}");
    }

    let mut params = BTreeMap::new();
    params.insert("x".to_string(), Value::Int(200));
    let literal = operator_and_skips(
        &g,
        "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k < 200 RETURN b.k LIMIT 100000",
        &empty,
    );
    let param = operator_and_skips(
        &g,
        "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k < $x RETURN b.k LIMIT 100000",
        &params,
    );
    assert_eq!(literal.0, param.0, "operator diverges: literal vs $param");
    assert_eq!(literal.1, param.1, "skip count diverges: literal vs $param");
    assert!(literal.1 > 0, "the literal form prunes groups");
}

/// The differential contract (ADR-0734 point 4): with the column source
/// attached, the zone-pruned filter answers exactly what the same graph's
/// compact records answer without a source — on clustered, random and
/// null-heavy data.
#[test]
fn zone_prune_equiv_filtered_results_match_store_off() {
    let n = 240;
    let query = "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) \
                 WHERE b.k > 100 AND b.k < 200 RETURN b.id LIMIT 100000";

    let random: Vec<Option<i64>> = (0..n)
        .map(|i| {
            let spread = (i as i64).wrapping_mul(2_654_435_761) % n as i64;
            Some(spread)
        })
        .collect();
    let null_heavy: Vec<Option<i64>> = (0..n)
        .map(|i| if i % 3 == 0 { Some(i as i64) } else { None })
        .collect();

    for (name, k) in [
        ("clustered", clustered(n)),
        ("random", random),
        ("null-heavy", null_heavy),
    ] {
        let with_source = chain_graph(&k);
        assert!(with_source.attach_column_source(source_from_graph_keys(
            &with_source,
            &["k", "j"],
            2,
            4
        )));
        let store_off = chain_graph(&k);

        let pruned = try_exec_cypher(&with_source, query).unwrap();
        let plain = try_exec_cypher(&store_off, query).unwrap();
        assert!(
            same_rows(&pruned, &plain),
            "{name}: the zone-pruned filter diverges from the store-off answer"
        );

        let records = profiled(&with_source, query);
        let record = served(&records);
        assert_eq!(record.kernel, Some(KernelRung::Chain { hops: 2 }), "{name}");
        if name == "clustered" {
            assert!(
                record.batch.zone_skips > 0,
                "{name}: the filter skipped at least one group"
            );
        }
    }
}

/// The measured cliff (ADR-0734 point 4): a sorted range predicate on a
/// clustered column skips at least 90 percent of the row groups without
/// decoding them — the group's statistics place every kept value in the first
/// few groups, so the remaining groups' columns never leave the file.
#[test]
fn zone_prune_sorted_range_skips_at_least_ninety_percent_of_groups() {
    let n = 400usize;
    let group_rows = 4usize;
    let g = chain_graph(&clustered(n));
    assert!(g.attach_column_source(source_from_graph_keys(&g, &["k"], 1, group_rows)));

    let records = profiled(
        &g,
        "MATCH (a:Anchor)-[:R]->(b:S)-[:R2]->(c:End) WHERE b.k < 20 RETURN b.k LIMIT 100000",
    );
    let skipped = served(&records).batch.zone_skips;
    let groups = (n / group_rows) as u64;
    assert!(
        skipped * 100 >= groups * 90,
        "skipped {skipped} of {groups} groups — under 90 percent"
    );
}
