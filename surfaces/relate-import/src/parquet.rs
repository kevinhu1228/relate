//! The Parquet row reader: a file's record batches presented as rows of
//! typed [`Cell`]s, under the file's own column names or a mapping's header
//! cells (ADR-0724). Column types are the file's; the cell conversion is
//! here, beside the reader.

use std::fs::File;

use arrow_array::cast::AsArray;
use arrow_array::temporal_conversions::{as_date, as_datetime};
use arrow_array::types::{
    ArrowTimestampType, Date32Type, Date64Type, Float32Type, Float64Type, Int16Type, Int32Type,
    Int64Type, Int8Type, TimestampMicrosecondType, TimestampMillisecondType,
    TimestampNanosecondType, TimestampSecondType, UInt16Type, UInt32Type, UInt64Type, UInt8Type,
};
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::{DataType, TimeUnit};
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use relate_core::temporal::Temporal;

use crate::error::{ImportError, Location, Result};
use crate::header::Cell;
use crate::mapping::Mapping;
use crate::row::{locate, Row};

/// One presented column: the name rows carry it under and the file column
/// that feeds it. One value, so a mapping replaces both at once.
struct Presented {
    name: String,
    pick: usize,
}

pub struct ParquetRows {
    /// The file's own column names.
    columns: Vec<String>,
    /// The columns rows are made of, in order: every file column, or a
    /// mapping's entries.
    presented: Vec<Presented>,
    reader: ParquetRecordBatchReader,
    batch: Option<RecordBatch>,
    next: usize,
    row_number: u64,
    /// Keeps a spooled remote file alive while it is read.
    _spool: Option<tempfile::NamedTempFile>,
}

impl ParquetRows {
    pub fn open(spec: &str, file: File, spool: Option<tempfile::NamedTempFile>) -> Result<Self> {
        let bad = |e: parquet::errors::ParquetError| ImportError::Validation {
            location: locate(spec),
            message: format!("not a readable Parquet file: {e}"),
        };
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(bad)?;
        let columns: Vec<String> = builder
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let reader = builder.with_batch_size(8192).build().map_err(bad)?;
        Ok(Self {
            presented: columns
                .iter()
                .enumerate()
                .map(|(pick, name)| Presented {
                    name: name.clone(),
                    pick,
                })
                .collect(),
            columns,
            reader,
            batch: None,
            next: 0,
            row_number: 0,
            _spool: spool,
        })
    }

    /// The names rows are presented under.
    pub fn names(&self) -> Vec<String> {
        self.presented.iter().map(|p| p.name.clone()).collect()
    }

    /// Present the file under a mapping: only the named source columns are
    /// read (in mapping order), the rest are ignored.
    pub fn apply_mapping(&mut self, mapping: &Mapping) -> std::result::Result<(), String> {
        let presented = mapping
            .entries()
            .iter()
            .map(|entry| {
                self.columns
                    .iter()
                    .position(|c| *c == entry.source)
                    .map(|pick| Presented {
                        name: entry.header.clone(),
                        pick,
                    })
                    .ok_or_else(|| {
                        format!(
                            "the mapping names column '{}', which the file lacks (columns: {})",
                            entry.source,
                            self.columns.join(", ")
                        )
                    })
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        self.presented = presented;
        Ok(())
    }

    pub fn next_row(&mut self, name: &str) -> Result<Option<Row>> {
        loop {
            if let Some(batch) = &self.batch {
                if self.next < batch.num_rows() {
                    let row = self.next;
                    self.next += 1;
                    self.row_number += 1;
                    let cells = self
                        .presented
                        .iter()
                        .map(|p| {
                            cell_at(
                                batch.column(p.pick).as_ref(),
                                row,
                                &self.columns[p.pick],
                                name,
                            )
                        })
                        .collect::<Result<Vec<_>>>()?;
                    return Ok(Some(Row {
                        line: self.row_number,
                        cells,
                    }));
                }
            }
            match self.reader.next() {
                None => return Ok(None),
                Some(Err(e)) => {
                    return Err(ImportError::Fatal(format!(
                        "{name}: Parquet read failed: {e}"
                    )))
                }
                Some(Ok(batch)) => {
                    self.batch = Some(batch);
                    self.next = 0;
                }
            }
        }
    }
}

/// A validation error naming the file and the column.
fn invalid(file: &str, column: &str, message: String) -> ImportError {
    ImportError::Validation {
        location: Location {
            file: file.into(),
            line: None,
            column: Some(column.into()),
        },
        message,
    }
}

fn out_of_range(file: &str, column: &str, what: &str) -> ImportError {
    invalid(
        file,
        column,
        format!("the {what} is outside the supported calendar range"),
    )
}

/// A timestamp as a temporal cell: a zoned column is an instant (UTC), a
/// zone-less one a wall clock. `None`: outside the calendar range.
fn timestamp_cell(array: &dyn Array, row: usize, unit: &TimeUnit, zoned: bool) -> Option<Cell> {
    fn at<T: ArrowTimestampType>(array: &dyn Array, row: usize, zoned: bool) -> Option<Temporal> {
        let naive = as_datetime::<T>(array.as_primitive::<T>().value(row))?;
        Some(if zoned {
            Temporal::DateTime {
                utc: naive,
                offset: 0,
                zone: None,
            }
        } else {
            Temporal::LocalDateTime(naive)
        })
    }
    let temporal = match unit {
        TimeUnit::Second => at::<TimestampSecondType>(array, row, zoned),
        TimeUnit::Millisecond => at::<TimestampMillisecondType>(array, row, zoned),
        TimeUnit::Microsecond => at::<TimestampMicrosecondType>(array, row, zoned),
        TimeUnit::Nanosecond => at::<TimestampNanosecondType>(array, row, zoned),
    }?;
    Some(Cell::Temporal(temporal))
}

/// A list cell: its elements as cells. A null element stays `Null`, and the
/// vector coercion names it.
fn list_cell(inner: ArrayRef, column: &str, file: &str) -> Result<Cell> {
    let mut items = Vec::with_capacity(inner.len());
    for i in 0..inner.len() {
        items.push(cell_at(&*inner, i, column, file)?);
    }
    Ok(Cell::List(items))
}

fn cell_at(array: &dyn Array, row: usize, column: &str, file: &str) -> Result<Cell> {
    use DataType::*;
    if array.is_null(row) {
        return Ok(Cell::Null);
    }
    Ok(match array.data_type() {
        Int8 => Cell::Int(array.as_primitive::<Int8Type>().value(row).into()),
        Int16 => Cell::Int(array.as_primitive::<Int16Type>().value(row).into()),
        Int32 => Cell::Int(array.as_primitive::<Int32Type>().value(row).into()),
        Int64 => Cell::Int(array.as_primitive::<Int64Type>().value(row)),
        UInt8 => Cell::Int(array.as_primitive::<UInt8Type>().value(row).into()),
        UInt16 => Cell::Int(array.as_primitive::<UInt16Type>().value(row).into()),
        UInt32 => Cell::Int(array.as_primitive::<UInt32Type>().value(row).into()),
        UInt64 => {
            let v = array.as_primitive::<UInt64Type>().value(row);
            Cell::Int(i64::try_from(v).map_err(|_| {
                invalid(
                    file,
                    column,
                    format!("{v} does not fit a 64-bit signed integer"),
                )
            })?)
        }
        Float32 => Cell::Float(array.as_primitive::<Float32Type>().value(row).into()),
        Float64 => Cell::Float(array.as_primitive::<Float64Type>().value(row)),
        Boolean => Cell::Bool(array.as_boolean().value(row)),
        Utf8 => Cell::Str(array.as_string::<i32>().value(row).to_string()),
        LargeUtf8 => Cell::Str(array.as_string::<i64>().value(row).to_string()),
        List(_) => list_cell(array.as_list::<i32>().value(row), column, file)?,
        LargeList(_) => list_cell(array.as_list::<i64>().value(row), column, file)?,
        FixedSizeList(..) => list_cell(array.as_fixed_size_list().value(row), column, file)?,
        Timestamp(unit, zone) => timestamp_cell(array, row, unit, zone.is_some())
            .ok_or_else(|| out_of_range(file, column, "timestamp"))?,
        Date32 => Cell::Temporal(Temporal::Date(
            as_date::<Date32Type>(array.as_primitive::<Date32Type>().value(row).into())
                .ok_or_else(|| out_of_range(file, column, "date"))?,
        )),
        Date64 => Cell::Temporal(Temporal::Date(
            as_date::<Date64Type>(array.as_primitive::<Date64Type>().value(row))
                .ok_or_else(|| out_of_range(file, column, "date"))?,
        )),
        other => {
            return Err(invalid(
                file,
                column,
                format!(
                    "column type {other} is not importable; cast it to int, float, boolean, string, date or timestamp"
                ),
            ))
        }
    })
}
