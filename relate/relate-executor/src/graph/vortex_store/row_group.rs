//! The row-group table (ADR-0734): one Vortex file per checkpoint part,
//! written with true `G`-row chunks (`with_row_block_size(G)` and no
//! byte-target coalescing, so the zone maps and the scan's split pruning work
//! at row-group granularity), an `id` column beside one nullable column per
//! promoted key, and per-group id ranges the engine keeps itself. This
//! module is the table alone — no graph, no memory charge, no dispatch;
//! the loader, the bounded decode cache and the reads build on it.

use std::collections::BTreeSet;

use relate_core::{Error, Result, Value};

use arrow::datatypes::{DataType as ArrowDataType, Schema as ArrowSchema};
use arrow::record_batch::RecordBatch;
use vortex::array::arrays::primitive::PrimitiveArray;
use vortex::array::arrays::struct_::{Struct, StructArray, StructArrayExt};
use vortex::array::arrays::varbin::VarBinArray;
use vortex::array::arrays::BoolArray;
use vortex::array::iter::ArrayIteratorAdapter;
use vortex::array::validity::Validity;
use vortex::array::{ArrayRef, IntoArray, MaskFuture, VortexSessionExecute};
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::{Buffer, ByteBuffer};
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteStrategyBuilder,
};
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::runtime::BlockingRuntime;
use vortex::io::session::RuntimeSessionExt;
use vortex::layout::layouts::zoned::Zoned;
use vortex::layout::LayoutReaderContext;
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

    /// The promoted type this column claims in its part — the per-(part,
    /// key) answer `carries` reads without decoding, and the type the
    /// decoded [`Column`](crate::exec::chunk::Column) is built in.
    fn kind(&self) -> PromotedKind {
        match self {
            Cells::Bool(_) => PromotedKind::Bool,
            Cells::Int(_) => PromotedKind::Int,
            Cells::Float(_) => PromotedKind::Float,
            Cells::Str(_) => PromotedKind::Utf8,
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

/// The typed buffer a promoted key claims in one part (ADR-0734): the same
/// key may be Int here, Float-or-residual there, so the answer is per
/// (part, key) and never global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PromotedKind {
    Bool,
    Int,
    Float,
    Utf8,
}

impl PromotedKind {
    /// The promoted kind an Arrow column carries — the loader's Arrow-batch
    /// column types (ADR-0734 point 2), `None` for any other Arrow type.
    fn of_arrow(data_type: &ArrowDataType) -> Option<Self> {
        match data_type {
            ArrowDataType::Boolean => Some(Self::Bool),
            ArrowDataType::Int64 => Some(Self::Int),
            ArrowDataType::Float64 => Some(Self::Float),
            ArrowDataType::Utf8 => Some(Self::Utf8),
            _ => None,
        }
    }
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
    /// Each promoted column's name and its type in this part, in write
    /// order — the per-part `carries` answer, carried beside the file
    /// because a residual key has no column to ask the schema about.
    columns: Vec<(String, PromotedKind)>,
    /// The sealed file's own length: the retained compressed chunks the
    /// column source charges to the memory counter (ADR-0734 point 9).
    file_bytes: u64,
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
        let kinds = columns
            .iter()
            .map(|column| (column.name.clone(), column.cells.kind()))
            .collect();
        seal(vec![table], ids, kinds, group_rows)
    }

    /// Seal one part's decoded Arrow batches (ADR-0734 point 2) into a
    /// table: `schema` is the batch shape the parquet loader projects — the
    /// `id` column first, then one nullable column per promoted key, the
    /// bare key as the field name. The batches are pulled from `batches` one
    /// at a time as the loader decodes them, and each is converted with the
    /// Vortex Arrow bridge's `from_arrow_record_batch`; the promoted columns
    /// never pass through `Node` or `PropertyMap`. The part's ids are checked
    /// strictly ascending across the batches, and its groups are the id
    /// runs of `group_rows` rows, so a node id locates its group as on the
    /// graph-built path.
    pub(super) fn from_arrow_batches(
        schema: &ArrowSchema,
        batches: impl Iterator<Item = Result<RecordBatch>>,
        group_rows: usize,
    ) -> Result<Self> {
        let fields = schema.fields();
        let id_field = fields
            .first()
            .ok_or_else(|| vortex_error("a column part needs an id column"))?;
        if id_field.name() != ID_COLUMN || id_field.data_type() != &ArrowDataType::Int64 {
            return Err(vortex_error(
                "a column part's first column is not the int64 id column",
            ));
        }
        let mut kinds = Vec::with_capacity(fields.len() - 1);
        let mut seen = BTreeSet::new();
        for field in &fields[1..] {
            let kind = PromotedKind::of_arrow(field.data_type()).ok_or_else(|| {
                vortex_error(format!(
                    "promoted column {:?} is not a promoted Arrow type",
                    field.name()
                ))
            })?;
            if field.name() == ID_COLUMN || !seen.insert(field.name().as_str()) {
                return Err(vortex_error(format!(
                    "column name {:?} is the id column or repeats",
                    field.name()
                )));
            }
            kinds.push((field.name().to_string(), kind));
        }
        // The session's runtime outlives the conversion — a handle whose
        // runtime is dropped cannot be used (the spike's panic).
        let rt = CurrentThreadRuntime::new();
        let session = VortexSession::default().with_handle(rt.handle());
        let arrow = session.arrow();
        let mut arrays: Vec<ArrayRef> = Vec::new();
        let mut ids: Vec<i64> = Vec::new();
        for batch in batches {
            let batch = batch?;
            if batch.schema().as_ref() != schema {
                return Err(vortex_error(
                    "a column part's batches disagree on their schema",
                ));
            }
            let column = batch
                .column(0)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .ok_or_else(|| vortex_error("a column part's id column is not int64"))?;
            ids.extend(column.values().iter().copied());
            arrays.push(
                arrow
                    .from_arrow_record_batch(batch, schema)
                    .map_err(vortex_error)?,
            );
        }
        seal(arrays, &ids, kinds, group_rows)
    }

    pub(super) fn rows(&self) -> usize {
        self.rows
    }

    pub(super) fn groups(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// The sealed file's byte length — the retained compressed chunks.
    pub(super) fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// The type `key` is promoted as in this part, or `None` when the key is
    /// residual here (it may still be a typed column in another part).
    pub(super) fn column_kind(&self, key: &str) -> Option<PromotedKind> {
        self.columns
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, kind)| *kind)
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

    /// The per-group zone (min, max, null count) for `column`, read from the
    /// file's own statistics: only the small zone table is decoded, never
    /// column data (ADR-0734 point 1; verified against the writer for every
    /// promoted type in the node-10 spike).
    pub(super) fn group_stats(&self, column: &str) -> Result<Vec<GroupZone>> {
        if self.groups.is_empty() {
            return Ok(Vec::new());
        }
        group_stats(&self.rt, &self.vfile, column)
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

    /// One group's ascending node ids, decoded once — the batched read locates
    /// each requested id's row inside its group by a binary search of this
    /// list (ADR-0734 point 3), so it reads it once per touched group rather
    /// than once per id.
    pub(super) fn group_ids(&self, group: usize) -> Result<Vec<i64>> {
        self.read_group(ID_COLUMN, group)?
            .into_iter()
            .map(|cell| match cell {
                Some(Value::Int(id)) => Ok(id),
                None => Err(vortex_error(format!("row group {group} has a null id"))),
                Some(other) => Err(vortex_error(format!(
                    "row group {group} has a non-integer id {other:?}"
                ))),
            })
            .collect()
    }
}

/// Seal `arrays` — the part's rows in `ids` order, split across the decoded
/// batches — into one table of `group_rows`-row groups with `columns`' kinds.
/// `write` (the graph-built path) and `from_arrow_batches` (the loader's
/// path) share this one writer, so both produce the same chunked file the
/// per-group reads expect.
fn seal(
    arrays: Vec<ArrayRef>,
    ids: &[i64],
    columns: Vec<(String, PromotedKind)>,
    group_rows: usize,
) -> Result<RowGroupTable> {
    if group_rows == 0 {
        return Err(vortex_error("a row group needs at least one row"));
    }
    if ids.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(vortex_error("part ids are not strictly ascending"));
    }
    let rows: usize = arrays.iter().map(|array| array.len()).sum();
    if arrays.is_empty() || rows != ids.len() {
        return Err(vortex_error(format!(
            "a part's batches hold {rows} rows for {} ids",
            ids.len()
        )));
    }
    let dtype = arrays[0].dtype().clone();
    let rt = CurrentThreadRuntime::new();
    let session = VortexSession::default().with_handle(rt.handle());
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(group_rows)
        .with_data_block_target_bytes(None)
        .build();
    let mut bytes = Vec::new();
    let iter = ArrayIteratorAdapter::new(dtype, arrays.into_iter().map(Ok));
    session
        .write_options()
        .with_strategy(strategy)
        .blocking(&rt)
        .write(&mut bytes, iter)
        .map_err(vortex_error)?;
    let file_bytes = bytes.len() as u64;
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
    Ok(RowGroupTable {
        session,
        rt,
        vfile,
        groups,
        columns,
        file_bytes,
        rows: ids.len(),
    })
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

/// One row group's zone: the min/max the writer recorded over the group's
/// non-null values (`None` for an all-null group or a kind with no bound),
/// and the group's null count. A string bound is the writer's
/// `bounded_min`/`bounded_max` truncation (64 bytes) — a bound on the
/// values, not a value, and indistinguishable from an exact one.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct GroupZone {
    pub(super) min: Option<Value>,
    pub(super) max: Option<Value>,
    pub(super) null_count: u64,
}

/// Read `column`'s zone table out of `vfile`'s own statistics: the min,
/// max and null_count cells, one row per row group. This is the node-10
/// spike's reader, ported: it walks to the column's `Zoned` layout (slot 1
/// is the zone table, slot 0 the data), projects it, and decodes the small
/// zone struct — no data chunk is touched.
fn group_stats<R: BlockingRuntime>(
    rt: &R,
    vfile: &VortexFile,
    column: &str,
) -> Result<Vec<GroupZone>> {
    use vortex::array::arrays::chunked::{Chunked, ChunkedArrayExt};

    // A zone scalar as an engine value; a bounded string bound is the
    // writer's truncation bound (a plain `bounded_min`, a `{bound, unknown}`
    // tuple for `bounded_max` whose first element is the bound).
    fn value_of(value: &ScalarValue) -> Result<Option<Value>> {
        Ok(match value {
            ScalarValue::Bool(flag) => Some(Value::Bool(*flag)),
            ScalarValue::Primitive(PValue::I64(v)) => Some(Value::Int(*v)),
            ScalarValue::Primitive(PValue::U64(v)) => Some(Value::Int(*v as i64)),
            ScalarValue::Primitive(PValue::F64(v)) => Some(Value::Float(*v)),
            ScalarValue::Utf8(text) => Some(Value::String(std::sync::Arc::from(text.as_str()))),
            ScalarValue::Tuple(elems) => match elems.first().and_then(|e| e.as_ref()) {
                Some(inner) => value_of(inner)?,
                None => None,
            },
            other => {
                return Err(vortex_error(format!(
                "a zone scalar {other:?} is outside the promoted statistics — a broken zone table"
            )))
            }
        })
    }

    // One zone column's cells, one per row group.
    fn scalars(field: &vortex::array::ArrayRef) -> Result<Vec<Option<Value>>> {
        let session = VortexSession::default();
        let chunks: Vec<vortex::array::ArrayRef> = match field.as_opt::<Chunked>() {
            Some(chunked) => (0..chunked.nchunks())
                .map(|i| chunked.chunk(i).clone())
                .collect(),
            None => vec![field.clone()],
        };
        let mut out = Vec::new();
        for chunk in chunks {
            let mut ctx = session.create_execution_ctx();
            let mut probe = chunk.repeated_probe();
            for row in 0..chunk.len() {
                let scalar = probe.execute_scalar(row, &mut ctx).map_err(vortex_error)?;
                let cell = match scalar.value() {
                    Some(value) => value_of(value)?,
                    None => None,
                };
                out.push(cell);
            }
        }
        Ok(out)
    }

    let root = vfile.footer().layout();
    // Slots are sparse (a nullable field may leave an empty slot), so match
    // the field by its slot name, never by the compacted child list.
    let col_slot = (0..root.nslots())
        .find(|&s| {
            root.slot_type(s)
                .is_some_and(|t| t.name().as_ref() == column)
        })
        .ok_or_else(|| vortex_error(format!("no column {column:?} in the part")))?;
    let col_layout = root
        .slot(col_slot)
        .map_err(vortex_error)?
        .ok_or_else(|| vortex_error(format!("no column {column:?} in the part")))?;
    // Depth-first to the column's zoned layout (the wrapper that owns the
    // zone table); the writer always puts one around a column's data.
    let mut zoned = None;
    let mut stack = vec![col_layout];
    while let Some(layout) = stack.pop() {
        if layout.as_opt::<Zoned>().is_some() {
            zoned = Some(layout);
            break;
        }
        if let Ok(children) = layout.children() {
            stack.extend(children);
        }
    }
    let zoned = zoned.ok_or_else(|| vortex_error(format!("no zone layout for {column:?}")))?;
    // A zoned layout's slot 1 is its zone table; slot 0 is the data.
    let zones_layout = zoned
        .slot(1)
        .map_err(vortex_error)?
        .ok_or_else(|| vortex_error(format!("no zone table for {column:?}")))?;
    let reader = zones_layout
        .new_reader(
            "zones".into(),
            vfile.segment_source(),
            vfile.session(),
            &LayoutReaderContext::default(),
        )
        .map_err(vortex_error)?;
    let expr = vortex::expr::root()
        .bind(reader.dtype())
        .map_err(vortex_error)?;
    let mask = MaskFuture::new_true(reader.row_count() as usize);
    let fut = reader
        .projection_evaluation(&(0..reader.row_count()), &expr, mask)
        .map_err(vortex_error)?;
    let array = rt.block_on(fut).map_err(vortex_error)?;
    let view = array
        .as_opt::<Struct>()
        .ok_or_else(|| vortex_error(format!("the zone table of {column:?} is not a struct")))?;
    let zone = |needle: &str| -> Result<Vec<Option<Value>>> {
        let name = view
            .names()
            .iter()
            .find(|name| name.as_ref().contains(needle))
            .ok_or_else(|| vortex_error(format!("no {needle} zone for {column:?}")))?
            .clone();
        let field = view.unmasked_field_by_name(name).map_err(vortex_error)?;
        scalars(field)
    };
    let mins = zone("min")?;
    let maxs = zone("max")?;
    let nulls = zone("null_count")?;
    mins.into_iter()
        .zip(maxs)
        .zip(nulls)
        .enumerate()
        .map(|(group, ((min, max), null))| {
            let null_count = match null {
                Some(Value::Int(count)) => u64::try_from(count).map_err(|_| {
                    vortex_error(format!("row group {group} has a negative null count"))
                })?,
                None => 0,
                Some(other) => {
                    return Err(vortex_error(format!(
                        "row group {group} null_count is {other:?}, not an integer"
                    )))
                }
            };
            Ok(GroupZone {
                min,
                max,
                null_count,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
