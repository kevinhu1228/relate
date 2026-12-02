//! Row-group table tests: round trips over id gaps and every promoted type,
//! the group boundaries, `locate`, and the write-side refusals.

use relate_core::Value;

use super::*;

fn s(text: &str) -> Option<String> {
    Some(text.to_string())
}

/// Ten ids with gaps; G = 4 gives groups of 4, 4 and 2 rows.
fn ids() -> Vec<i64> {
    vec![2, 3, 7, 8, 20, 21, 22, 40, 41, 100]
}

fn columns() -> Vec<InputColumn> {
    vec![
        InputColumn {
            name: "age".into(),
            cells: Cells::Int(vec![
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
            ]),
        },
        InputColumn {
            name: "name".into(),
            cells: Cells::Str(vec![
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
            ]),
        },
        InputColumn {
            name: "score".into(),
            cells: Cells::Float(vec![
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
            ]),
        },
        InputColumn {
            name: "ok".into(),
            cells: Cells::Bool(vec![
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
            ]),
        },
    ]
}

fn expect(column: &str) -> Vec<Option<Value>> {
    let cols = columns();
    let col = cols.iter().find(|c| c.name == column).unwrap();
    match &col.cells {
        Cells::Int(v) => v.iter().map(|c| c.map(Value::Int)).collect(),
        Cells::Float(v) => v.iter().map(|c| c.map(Value::Float)).collect(),
        Cells::Bool(v) => v.iter().map(|c| c.map(Value::Bool)).collect(),
        Cells::Str(v) => v
            .iter()
            .map(|c| c.as_deref().map(|t| Value::String(t.into())))
            .collect(),
    }
}

#[test]
fn every_group_decodes_to_its_slice_of_every_column() {
    let table = RowGroupTable::write(&ids(), &columns(), 4).expect("write");
    assert_eq!(table.rows(), 10);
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
fn locate_finds_present_ids_and_refuses_absent_ones() {
    let ids = ids();
    let table = RowGroupTable::write(&ids, &columns(), 4).expect("write");
    for (row, id) in ids.iter().enumerate() {
        let (group, in_group) = table.locate(*id).expect("locate").expect("present");
        assert_eq!(group * 4 + in_group, row, "id {id}");
    }
    // Below the first id, in a gap inside a group, between groups, past the last.
    for absent in [0, 1, 4, 19, 23, 39, 42, 99, 101, i64::MAX] {
        assert_eq!(table.locate(absent).expect("locate"), None, "id {absent}");
    }
}

#[test]
fn a_single_group_part_and_an_empty_part_are_valid() {
    let table = RowGroupTable::write(&ids(), &columns(), 1000).expect("write");
    assert_eq!(table.groups().len(), 1);
    assert_eq!(table.read_group("age", 0).expect("read"), expect("age"));
    let empty = RowGroupTable::write(&[], &[], 4).expect("empty");
    assert_eq!(empty.groups().len(), 0);
    assert_eq!(empty.locate(1).expect("locate"), None);
}

#[test]
fn the_write_refuses_malformed_input() {
    let err = |ids: &[i64], cols: &[InputColumn], g: usize| {
        RowGroupTable::write(ids, cols, g)
            .err()
            .map(|e| e.to_string())
    };
    assert!(err(&[1, 2], &[], 0).unwrap().contains("at least one row"));
    assert!(err(&[2, 2], &[], 4).unwrap().contains("strictly ascending"));
    assert!(err(&[3, 2], &[], 4).unwrap().contains("strictly ascending"));
    let ragged = [InputColumn {
        name: "k".into(),
        cells: Cells::Int(vec![Some(1)]),
    }];
    assert!(err(&[1, 2], &ragged, 4)
        .unwrap()
        .contains("1 cells for 2 ids"));
    let dup = [
        InputColumn {
            name: "k".into(),
            cells: Cells::Int(vec![Some(1)]),
        },
        InputColumn {
            name: "k".into(),
            cells: Cells::Int(vec![Some(2)]),
        },
    ];
    assert!(err(&[1], &dup, 4).unwrap().contains("repeats"));
    let id_named = [InputColumn {
        name: "id".into(),
        cells: Cells::Int(vec![Some(1)]),
    }];
    assert!(err(&[1], &id_named, 4).unwrap().contains("id column"));
}

#[test]
fn a_group_read_out_of_range_is_a_typed_error() {
    let table = RowGroupTable::write(&ids(), &columns(), 4).expect("write");
    assert!(table.read_group("age", 3).is_err());
    assert!(table.read_group("nope", 0).is_err());
}

/// A column source whose decoded value does not fit its metadata's claimed
/// kind is a broken column: the columnar scan's chunk constructor surfaces
/// the typed storage error, never a fall-through to a null default.
#[test]
fn columnar_read_decode_failure_is_a_typed_storage_error() {
    let mut table = RowGroupTable::write(
        &[1, 2, 3, 4],
        &[InputColumn {
            name: "k".into(),
            cells: Cells::Int(vec![Some(1), Some(2), Some(3), Some(4)]),
        }],
        2,
    )
    .expect("write");
    // The metadata lies: it claims a Utf8 column while the file holds Ints.
    table.columns = vec![("k".to_string(), PromotedKind::Utf8)];
    let source = super::super::ColumnSource::new(vec![table], 1 << 20, 0);
    let error = source
        .chunk_column(&[1, 2, 3, 4], "k")
        .expect_err("a broken column is a typed storage error");
    assert!(error.to_string().contains("broken column"), "got {error}");
}
