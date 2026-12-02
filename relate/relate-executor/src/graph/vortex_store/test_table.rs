//! Test-only construction: one Arrow batch of typed cells sealed through
//! [`RowGroupTable::from_arrow_batches`] — the loader's one write path since
//! ADR-0665's graph-built store retired — and the store-on / store-off arms
//! built over it, parametrized by a population's properties and its promoted
//! columns (ADR-0734 point 8). The tests keep their typed-cell shape without
//! a second production constructor or a fixture copy per reader family.

use std::collections::BTreeMap;
use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use relate_core::{Error, Node, PropertyMap, Result, Value};

use crate::graph::Graph;

use super::row_group::RowGroupTable;
use super::ColumnSource;

/// One column of the promoted Arrow type, one cell per row; `None` is the
/// absent cell.
pub(super) fn ints(values: Vec<Option<i64>>) -> ArrayRef {
    Arc::new(Int64Array::from(values))
}

pub(super) fn floats(values: Vec<Option<f64>>) -> ArrayRef {
    Arc::new(Float64Array::from(values))
}

pub(super) fn bools(values: Vec<Option<bool>>) -> ArrayRef {
    Arc::new(BooleanArray::from(values))
}

pub(super) fn strings(values: Vec<Option<String>>) -> ArrayRef {
    Arc::new(StringArray::from_iter(values.iter().map(Option::as_deref)))
}

/// Seal `ids` and `columns` into a table of `group_rows`-row groups.
pub(super) fn table(
    ids: &[i64],
    columns: Vec<(&str, ArrayRef)>,
    group_rows: usize,
) -> RowGroupTable {
    try_table(ids, columns, group_rows).expect("the test table seals")
}

/// [`table`]'s fallible form, for the write-side refusals.
pub(super) fn try_table(
    ids: &[i64],
    columns: Vec<(&str, ArrayRef)>,
    group_rows: usize,
) -> Result<RowGroupTable> {
    let mut fields = vec![Field::new("id", DataType::Int64, false)];
    let mut arrays: Vec<ArrayRef> = vec![Arc::new(Int64Array::from(ids.to_vec()))];
    for (name, array) in columns {
        fields.push(Field::new(name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays)
        .map_err(|error| Error::storage(error.to_string()))?;
    RowGroupTable::from_arrow_batches(schema.as_ref(), std::iter::once(Ok(batch)), group_rows)
}

/// The store-off arm of a store-on test: `rows` `:Item` rows installed by
/// plain writes, so every key lives in its compact record.
pub(super) fn store_off(rows: i64, props: impl Fn(i64) -> BTreeMap<String, Value>) -> Graph {
    let graph = Graph::default();
    graph.begin_write().unwrap();
    for i in 0..rows {
        graph.create_node(vec!["Item".into()], props(i)).unwrap();
    }
    graph.commit_write();
    graph
}

/// The store-on arm: the same rows arrive as a restore, and one attached
/// column source carries `columns` (one cell per row) for the same ids,
/// `group_rows` rows per row group. `drop_promoted` leaves each column's key
/// out of the compact records — the loader's shape (ADR-0734 point 8); false
/// keeps it beside the source, the double write the drop replaced.
///
/// The fixture builds the graph only; a reader that consults an index calls
/// `rebuild_indexes` on the result.
pub(super) fn store_on(
    rows: i64,
    group_rows: usize,
    props: impl Fn(i64) -> BTreeMap<String, Value>,
    columns: Vec<(&str, ArrayRef)>,
    drop_promoted: bool,
) -> Graph {
    let graph = Graph::default();
    // A commit timestamp above the restore birth, as a real checkpoint open
    // sets before loading; the rows restore at `RESTORED_XMIN`.
    graph.set_commit_ts(16);
    let nodes: Vec<Node> = (0..rows)
        .map(|i| {
            let mut properties = props(i);
            if drop_promoted {
                for (key, _) in &columns {
                    properties.remove(*key);
                }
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
    let part = table(&ids, columns, group_rows);
    let source = Arc::new(ColumnSource::new(vec![part], 1 << 20, ts));
    assert!(graph.attach_column_source(source), "a source is attached");
    graph
}
