//! The row-group table (ADR-0734): one Vortex file per checkpoint part,
//! written with true `G`-row chunks (`with_row_block_size(G)` and no
//! byte-target coalescing, so the zone maps and the scan's split pruning work
//! at row-group granularity), an `id` column beside one nullable column per
//! promoted key, and per-group id ranges the engine keeps itself. This
//! module is the table alone — no graph, no memory charge, no dispatch;
//! the loader, the bounded decode cache and the reads build on it.

use relate_core::{Error, Result, Value};

use vortex::array::arrays::primitive::PrimitiveArray;
use vortex::array::arrays::struct_::StructArray;
use vortex::array::arrays::varbin::VarBinArray;
use vortex::array::arrays::BoolArray;
use vortex::array::validity::Validity;
use vortex::array::{IntoArray, VortexSessionExecute};
use vortex::buffer::{Buffer, ByteBuffer};
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteStrategyBuilder,
};
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::runtime::BlockingRuntime;
use vortex::io::session::RuntimeSessionExt;
use vortex::scalar::{PValue, Scalar, ScalarValue};
use vortex::session::VortexSession;
use vortex::VortexSessionDefault;

use super::columns::{chunks, projected_in};
use super::vortex_error;

/// The id column's name; a promoted key may not take it.
const ID_COLUMN: &str = "id";

/// One promoted column's cells, one per input row; `None` = the key is
/// absent on that row (the checkpoint's null cell).
pub(super) enum Cells {
    Bool(Vec<Option<bool>>),
    Int(Vec<Option<i64>>),
    Float(Vec<Option<f64>>),
    Str(Vec<Option<String>>),
}

impl Cells {
    fn len(&self) -> usize {
        match self {
            Cells::Bool(v) => v.len(),
            Cells::Int(v) => v.len(),
            Cells::Float(v) => v.len(),
            Cells::Str(v) => v.len(),
        }
    }

    fn to_array(&self) -> vortex::array::ArrayRef {
        match self {
            Cells::Bool(v) => BoolArray::from_iter(v.iter().copied()).into_array(),
            Cells::Int(v) => {
                let data: Vec<i64> = v.iter().map(|c| c.unwrap_or(0)).collect();
                let valid: Vec<bool> = v.iter().map(Option::is_some).collect();
                PrimitiveArray::new(Buffer::from(data), Validity::from_iter(valid)).into_array()
            }
            Cells::Float(v) => {
                let data: Vec<f64> = v.iter().map(|c| c.unwrap_or(0.0)).collect();
                let valid: Vec<bool> = v.iter().map(Option::is_some).collect();
                PrimitiveArray::new(Buffer::from(data), Validity::from_iter(valid)).into_array()
            }
            Cells::Str(v) => {
                let data: Vec<Option<&str>> = v.iter().map(|c| c.as_deref()).collect();
                VarBinArray::from_nullable_strs(data).into_array()
            }
        }
    }
}

/// One named promoted column of a part.
pub(super) struct InputColumn {
    pub(super) name: String,
    pub(super) cells: Cells,
}

/// One row group's engine-side metadata: where it sits and which node ids
/// it spans. Zone statistics (min, max, null count) are Vortex's own and
/// live in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupMeta {
    pub(super) first_row: usize,
    pub(super) rows: usize,
    pub(super) id_min: i64,
    pub(super) id_max: i64,
}

/// A sealed part: the Vortex file plus the runtime and session that read it.
pub(super) struct RowGroupTable {
    session: VortexSession,
    rt: CurrentThreadRuntime,
    vfile: VortexFile,
    groups: Vec<GroupMeta>,
    rows: usize,
}

impl RowGroupTable {
    /// Seal `columns` (all `ids.len()` rows) into a table of `group_rows`-row
    /// groups. `ids` must be strictly ascending (a part's own invariant);
    /// every column must carry one cell per id and a unique, non-`id` name.
    pub(super) fn write(ids: &[i64], columns: &[InputColumn], group_rows: usize) -> Result<Self> {
        if group_rows == 0 {
            return Err(vortex_error("a row group needs at least one row"));
        }
        if ids.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(vortex_error("part ids are not strictly ascending"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for column in columns {
            if column.name == ID_COLUMN || !seen.insert(column.name.as_str()) {
                return Err(vortex_error(format!(
                    "column name {:?} is the id column or repeats",
                    column.name
                )));
            }
            if column.cells.len() != ids.len() {
                return Err(vortex_error(format!(
                    "column {:?} has {} cells for {} ids",
                    column.name,
                    column.cells.len(),
                    ids.len()
                )));
            }
        }
        let mut names: Vec<&str> = vec![ID_COLUMN];
        let mut children =
            vec![
                PrimitiveArray::new(Buffer::from(ids.to_vec()), Validity::NonNullable).into_array(),
            ];
        for column in columns {
            names.push(column.name.as_str());
            children.push(column.cells.to_array());
        }
        let table = StructArray::try_new(names.into(), children, ids.len(), Validity::NonNullable)
            .map_err(vortex_error)?
            .into_array();

        let rt = CurrentThreadRuntime::new();
        let session = VortexSession::default().with_handle(rt.handle());
        let strategy = WriteStrategyBuilder::from_session(&session)
            .with_row_block_size(group_rows)
            .with_data_block_target_bytes(None)
            .build();
        let mut bytes = Vec::new();
        session
            .write_options()
            .with_strategy(strategy)
            .blocking(&rt)
            .write(&mut bytes, table.to_array_iterator())
            .map_err(vortex_error)?;
        let vfile = session
            .open_options()
            .open_buffer(ByteBuffer::copy_from(&bytes))
            .map_err(vortex_error)?;
        let groups = ids
            .chunks(group_rows)
            .enumerate()
            .map(|(g, chunk)| GroupMeta {
                first_row: g * group_rows,
                rows: chunk.len(),
                id_min: chunk[0],
                id_max: chunk[chunk.len() - 1],
            })
            .collect();
        Ok(Self {
            session,
            rt,
            vfile,
            groups,
            rows: ids.len(),
        })
    }

    pub(super) fn rows(&self) -> usize {
        self.rows
    }

    pub(super) fn groups(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// One column of one row group, decoded: the only decode path — a whole
    /// column is never read.
    pub(super) fn read_group(&self, column: &str, group: usize) -> Result<Vec<Option<Value>>> {
        let meta = self
            .groups
            .get(group)
            .ok_or_else(|| vortex_error(format!("row group {group} is out of range")))?;
        let range = meta.first_row as u64..(meta.first_row + meta.rows) as u64;
        let field = projected_in(&self.rt, &self.vfile, column, Some(range))?;
        let mut values = Vec::with_capacity(meta.rows);
        for chunk in chunks(&field) {
            let mut ctx = self.session.create_execution_ctx();
            let mut probe = chunk.repeated_probe();
            for row in 0..chunk.len() {
                let scalar = probe.execute_scalar(row, &mut ctx).map_err(vortex_error)?;
                values.push(scalar_value(&scalar)?);
            }
        }
        if values.len() != meta.rows {
            return Err(vortex_error(format!(
                "row group {group} of {column:?} decoded {} rows, expected {}",
                values.len(),
                meta.rows
            )));
        }
        Ok(values)
    }

    /// The (group, row-in-group) of node `id`, or `None` when this part does
    /// not hold it: a binary search of the group id ranges, then one of the
    /// group's own (ascending) ids.
    pub(super) fn locate(&self, id: i64) -> Result<Option<(usize, usize)>> {
        let group = self.groups.partition_point(|meta| meta.id_max < id);
        let Some(meta) = self.groups.get(group) else {
            return Ok(None);
        };
        if id < meta.id_min {
            return Ok(None);
        }
        let ids = self.read_group(ID_COLUMN, group)?;
        let found = ids.binary_search_by(|cell| match cell {
            Some(Value::Int(value)) => value.cmp(&id),
            _ => std::cmp::Ordering::Greater,
        });
        Ok(found.ok().map(|row| (group, row)))
    }
}

/// A decoded scalar as an engine value: `None` is the absent cell.
fn scalar_value(scalar: &Scalar) -> Result<Option<Value>> {
    match scalar.value() {
        None => Ok(None),
        Some(ScalarValue::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
        Some(ScalarValue::Primitive(PValue::I64(v))) => Ok(Some(Value::Int(*v))),
        Some(ScalarValue::Primitive(PValue::F64(v))) => Ok(Some(Value::Float(*v))),
        Some(ScalarValue::Utf8(text)) => {
            Ok(Some(Value::String(std::sync::Arc::from(text.as_str()))))
        }
        Some(other) => Err(Error::storage(format!(
            "a decoded {other:?} is outside the promoted column set — a broken column"
        ))),
    }
}

#[cfg(test)]
mod tests;
