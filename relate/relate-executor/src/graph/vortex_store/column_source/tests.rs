//! Column-source tests: per-group id ranges, typed decoded columns and
//! stats-seeded zones, per-part `carries`, the bounded decode cache's charge
//! into `structure_bytes`, and the peak-bytes independence from column
//! length.

use std::sync::Arc;

use relate_core::Value;

use crate::exec::chunk::Column;
use crate::graph::Graph;

use super::super::row_group::{Cells, GroupZone, InputColumn, PromotedKind, RowGroupTable};
use super::ColumnSource;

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
    let probe = ColumnSource::new(vec![int_part(8, 4)], u64::MAX);
    let _ = probe.column(0, "v", 0).expect("decode").expect("carried");
    let bytes = probe.cache_bytes();
    assert!(bytes > 0, "the probe decoded a group into the cache");
    bytes
}

#[test]
fn column_source_serves_group_ranges_columns_and_zones() {
    let source = ColumnSource::new(vec![sample_table()], 1 << 20);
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

    let source = ColumnSource::new(vec![int_table, float_table, residual_table], 1 << 20);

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
    let source = ColumnSource::new(vec![int_part(64, 4)], budget);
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

    let short = ColumnSource::new(vec![int_part(8, 4)], budget);
    for group in 0..short.groups(0).expect("part 0").len() {
        let _ = short
            .column(0, "v", group)
            .expect("decode")
            .expect("carried");
    }

    let long = ColumnSource::new(vec![int_part(4096, 4)], budget);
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
    let source = Arc::new(ColumnSource::new(vec![table], 1 << 20));
    let _ = source.column(0, "v", 0).expect("decode").expect("carried");
    let cache = source.cache_bytes();
    assert!(cache > 0, "the read decoded a group into the cache");
    let charged = compressed + cache;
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
