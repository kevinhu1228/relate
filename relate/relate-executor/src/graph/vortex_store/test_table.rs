//! Test-only row-group table construction: one Arrow batch of typed cells
//! sealed through [`RowGroupTable::from_arrow_batches`] — the loader's one
//! write path since ADR-0665's graph-built store retired. The tests keep
//! their typed-cell shape without a second production constructor.

use std::sync::Arc;

use arrow::array::{ArrayRef, BooleanArray, Float64Array, Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use relate_core::{Error, Result};

use super::row_group::RowGroupTable;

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
