//! Row-group table tests: round trips over id gaps and every promoted type,
//! the group boundaries, and the write-side refusals.

use std::sync::Arc;

use relate_core::Value;

use super::super::test_table::{bools, floats, ints, strings, table, try_table};
use super::*;

fn s(text: &str) -> Option<String> {
    Some(text.to_string())
}

/// Ten ids with gaps; G = 4 gives groups of 4, 4 and 2 rows.
fn ids() -> Vec<i64> {
    vec![2, 3, 7, 8, 20, 21, 22, 40, 41, 100]
}

fn ages() -> Vec<Option<i64>> {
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
    ]
}

fn names() -> Vec<Option<String>> {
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
    ]
}

fn scores() -> Vec<Option<f64>> {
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
    ]
}

fn flags() -> Vec<Option<bool>> {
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
    ]
}

fn columns() -> Vec<(&'static str, arrow::array::ArrayRef)> {
    vec![
        ("age", ints(ages())),
        ("name", strings(names())),
        ("score", floats(scores())),
        ("ok", bools(flags())),
    ]
}

fn expect(column: &str) -> Vec<Option<Value>> {
    match column {
        "age" => ages().into_iter().map(|c| c.map(Value::Int)).collect(),
        "name" => names()
            .into_iter()
            .map(|c| c.map(|t| Value::String(Arc::from(t))))
            .collect(),
        "score" => scores().into_iter().map(|c| c.map(Value::Float)).collect(),
        "ok" => flags().into_iter().map(|c| c.map(Value::Bool)).collect(),
        other => panic!("no column {other}"),
    }
}

#[test]
fn every_group_decodes_to_its_slice_of_every_column() {
    let table = table(&ids(), columns(), 4);
    assert_eq!(
        table.groups(),
        &[
            GroupMeta {
                first_row: 0,
                rows: 4,
                id_min: 2,
                id_max: 8
            },
            GroupMeta {
                first_row: 4,
                rows: 4,
                id_min: 20,
                id_max: 40
            },
            GroupMeta {
                first_row: 8,
                rows: 2,
                id_min: 41,
                id_max: 100
            },
        ]
    );
    for column in ["age", "name", "score", "ok"] {
        let want = expect(column);
        let mut got = Vec::new();
        for group in 0..table.groups().len() {
            got.extend(table.read_group(column, group).expect("read"));
        }
        assert_eq!(got, want, "column {column}");
    }
}

#[test]
fn a_single_group_part_and_an_empty_part_are_valid() {
    let part = table(&ids(), columns(), 1000);
    assert_eq!(part.groups().len(), 1);
    assert_eq!(part.read_group("age", 0).expect("read"), expect("age"));
    let empty = table(&[], Vec::new(), 4);
    assert_eq!(empty.groups().len(), 0);
}

#[test]
fn the_table_refuses_malformed_input() {
    let one = |value: i64| ints(vec![Some(value)]);
    let err = |ids: &[i64], cols: Vec<(&str, arrow::array::ArrayRef)>, g: usize| {
        try_table(ids, cols, g).err().map(|e| e.to_string())
    };
    assert!(err(&[1, 2], vec![("k", ints(vec![Some(1), Some(2)]))], 0)
        .unwrap()
        .contains("at least one row"));
    assert!(err(&[2, 2], vec![("k", ints(vec![Some(1), Some(2)]))], 4)
        .unwrap()
        .contains("strictly ascending"));
    assert!(err(&[3, 2], vec![("k", ints(vec![Some(1), Some(2)]))], 4)
        .unwrap()
        .contains("strictly ascending"));
    assert!(err(&[1], vec![("k", one(1)), ("k", one(2))], 4)
        .unwrap()
        .contains("repeats"));
    assert!(err(&[1], vec![("id", one(1))], 4)
        .unwrap()
        .contains("id column"));
}

#[test]
fn a_group_read_out_of_range_is_a_typed_error() {
    let table = table(&ids(), columns(), 4);
    assert!(table.read_group("age", 3).is_err());
    assert!(table.read_group("nope", 0).is_err());
}

/// A column source whose decoded value does not fit its metadata's claimed
/// kind is a broken column: the columnar scan's chunk constructor surfaces
/// the typed storage error, never a fall-through to a null default.
#[test]
fn columnar_read_decode_failure_is_a_typed_storage_error() {
    let mut table = table(
        &[1, 2, 3, 4],
        vec![("k", ints(vec![Some(1), Some(2), Some(3), Some(4)]))],
        2,
    );
    // The metadata lies: it claims a Utf8 column while the file holds Ints.
    table.columns = vec![("k".to_string(), PromotedKind::Utf8)];
    let source = super::super::ColumnSource::new(vec![table], 1 << 20, 0);
    let error = source
        .chunk_column(&[1, 2, 3, 4], "k")
        .expect_err("a broken column is a typed storage error");
    assert!(error.to_string().contains("broken column"), "got {error}");
}
