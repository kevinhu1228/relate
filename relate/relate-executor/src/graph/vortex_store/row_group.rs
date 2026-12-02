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
use vortex::array::arrays::struct_::{Struct, StructArrayExt};
use vortex::array::iter::ArrayIteratorAdapter;
use vortex::array::{ArrayRef, MaskFuture, VortexSessionExecute};
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::ByteBuffer;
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

    /// The Arrow type a rebuilt column of this kind is sealed as — the
    /// inverse of [`Self::of_arrow`], for the seal's rewrite.
    fn arrow_type(self) -> ArrowDataType {
        match self {
            Self::Bool => ArrowDataType::Boolean,
            Self::Int => ArrowDataType::Int64,
            Self::Float => ArrowDataType::Float64,
            Self::Utf8 => ArrowDataType::Utf8,
        }
    }
}

/// One row's committed state in a part the seal rewrites (ADR-0734 point 6):
/// its promoted cells in the part's column order, or the row is gone.
pub(super) type RowPatch = Option<Vec<Option<Value>>>;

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
    /// The part's row-group size `G`: a sealed rewrite keeps the same group
    /// boundaries for every group that still has rows.
    group_rows: usize,
    /// The sealed file's own length: the retained compressed chunks the
    /// column source charges to the memory counter (ADR-0734 point 9).
    file_bytes: u64,
}

impl RowGroupTable {
    /// Seal one part's decoded Arrow batches (ADR-0734 point 2) into a
    /// table: `schema` is the batch shape the parquet loader projects — the
    /// `id` column first, then one nullable column per promoted key, the
    /// bare key as the field name. The batches are pulled from `batches` one
    /// at a time as the loader decodes them, and each is converted with the
    /// Vortex Arrow bridge's `from_arrow_record_batch`; the promoted columns
    /// never pass through `Node` or `PropertyMap`. The part's ids are checked
    /// strictly ascending across the batches, and its groups are the id
    /// runs of `group_rows` rows, so a node id locates its part and group by
    /// the group id ranges.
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

    /// Rewrite this part with the seal's committed delta rows folded in
    /// (ADR-0734 point 6): each patched row's promoted cells are replaced by
    /// its committed values, a row patched gone is dropped, and every other
    /// row is carried through from this table — the part's own file, never
    /// the graph. The rewritten table keeps the original group size, and
    /// `None` means no row survived. A cell that does not fit its column's
    /// promoted type is a typed storage error, never a coercion.
    pub(super) fn rewrite(
        &self,
        patches: &std::collections::HashMap<relate_core::NodeId, RowPatch>,
    ) -> Result<Option<RowGroupTable>> {
        let fields = self.arrow_schema()?;
        let mut batches = Vec::new();
        for (group, meta) in self.groups.iter().enumerate() {
            let ids = self.group_ids(group)?;
            let mut columns = Vec::with_capacity(self.columns.len());
            for (name, _) in &self.columns {
                columns.push(self.read_group(name, group)?);
            }
            let mut kept: Vec<usize> = Vec::with_capacity(meta.rows);
            for (row, id) in ids.iter().enumerate() {
                match patches.get(id) {
                    Some(None) => continue,
                    Some(Some(cells)) => {
                        if cells.len() != columns.len() {
                            return Err(vortex_error(format!(
                                "row {id} carries {} cells for a {}-column part",
                                cells.len(),
                                columns.len()
                            )));
                        }
                        for (column, cell) in columns.iter_mut().zip(cells) {
                            column[row] = cell.clone();
                        }
                    }
                    None => {}
                }
                kept.push(row);
            }
            if kept.is_empty() {
                continue;
            }
            let kept_ids: Vec<i64> = kept.iter().map(|&row| ids[row]).collect();
            let mut arrays: Vec<arrow::array::ArrayRef> = vec![std::sync::Arc::new(
                arrow::array::Int64Array::from(kept_ids),
            )];
            for ((_, kind), cells) in self.columns.iter().zip(&columns) {
                arrays.push(typed_array(
                    *kind,
                    kept.iter().map(|&row| cells[row].clone()),
                )?);
            }
            batches.push(
                RecordBatch::try_new(std::sync::Arc::new(fields.clone()), arrays)
                    .map_err(|error| vortex_error(error.to_string()))?,
            );
        }
        if batches.is_empty() {
            return Ok(None);
        }
        RowGroupTable::from_arrow_batches(
            fields.as_ref(),
            batches.into_iter().map(Ok),
            self.group_rows,
        )
        .map(Some)
    }

    /// This table's Arrow schema: the `id` column, then one nullable column
    /// per promoted key in write order — the shape a rewrite seals.
    fn arrow_schema(&self) -> Result<ArrowSchema> {
        use arrow::datatypes::Field;
        let mut fields = vec![Field::new(ID_COLUMN, ArrowDataType::Int64, false)];
        for (name, kind) in &self.columns {
            fields.push(Field::new(name, kind.arrow_type(), true));
        }
        Ok(ArrowSchema::new(fields))
    }

    /// The promoted columns' names and kinds, in write order.
    pub(super) fn columns(&self) -> &[(String, PromotedKind)] {
        &self.columns
    }

    pub(super) fn groups(&self) -> &[GroupMeta] {
        &self.groups
    }

    /// The sealed file's byte length — the retained compressed chunks.
    pub(super) fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// The names of this part's promoted columns, in write order — the keys
    /// of which this part carries a column.
    pub(super) fn column_names(&self) -> impl Iterator<Item = &str> {
        self.columns.iter().map(|(name, _)| name.as_str())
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
        if decode_fault() {
            return Err(vortex_error(
                "injected corrupt chunk: the row group refused to decode",
            ));
        }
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
/// batches — into one table of `group_rows`-row groups with `columns`' kinds:
/// the loader's one write path, producing the chunked file the per-group
/// reads expect.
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
        group_rows,
        file_bytes,
    })
}

/// One column's rebuilt Arrow array for a rewrite: the kept rows' committed
/// cells, typed by the part's promoted kind. A cell of another value kind is
/// a broken column — the typed storage error, never a silent null.
fn typed_array(
    kind: PromotedKind,
    cells: impl Iterator<Item = Option<Value>>,
) -> Result<arrow::array::ArrayRef> {
    use arrow::array::{BooleanArray, Float64Array, Int64Array, StringArray};
    fn wrong(kind: &str, value: &Value) -> Error {
        Error::storage(format!(
            "a sealed {kind} column holds {value:?} — a broken column"
        ))
    }
    Ok(match kind {
        PromotedKind::Int => {
            let cells = cells
                .map(|cell| match cell {
                    Some(Value::Int(value)) => Ok(Some(value)),
                    None => Ok(None),
                    Some(other) => Err(wrong("Int", &other)),
                })
                .collect::<Result<Vec<_>>>()?;
            std::sync::Arc::new(Int64Array::from(cells))
        }
        PromotedKind::Float => {
            let cells = cells
                .map(|cell| match cell {
                    Some(Value::Float(value)) => Ok(Some(value)),
                    None => Ok(None),
                    Some(other) => Err(wrong("Float", &other)),
                })
                .collect::<Result<Vec<_>>>()?;
            std::sync::Arc::new(Float64Array::from(cells))
        }
        PromotedKind::Bool => {
            let cells = cells
                .map(|cell| match cell {
                    Some(Value::Bool(value)) => Ok(Some(value)),
                    None => Ok(None),
                    Some(other) => Err(wrong("Bool", &other)),
                })
                .collect::<Result<Vec<_>>>()?;
            std::sync::Arc::new(BooleanArray::from(cells))
        }
        PromotedKind::Utf8 => {
            let cells = cells
                .map(|cell| match cell {
                    Some(Value::String(value)) => Ok(Some(value.to_string())),
                    None => Ok(None),
                    Some(other) => Err(wrong("Utf8", &other)),
                })
                .collect::<Result<Vec<_>>>()?;
            std::sync::Arc::new(StringArray::from_iter(cells.iter().map(Option::as_deref)))
        }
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

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// Whether a column decode refuses — the corrupt-chunk fault the store's
    /// hard-error tests inject (`false` = decode normally).
    static DECODE_FAULT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(any(test, feature = "test-hooks"))]
fn decode_fault() -> bool {
    DECODE_FAULT.with(std::cell::Cell::get)
}

/// A production build injects no decode fault.
#[cfg(not(any(test, feature = "test-hooks")))]
fn decode_fault() -> bool {
    false
}

/// Run `f` with every column decode refusing as a corrupt chunk does — the
/// hard error a store-on read must report once the loader dropped the
/// promoted keys from the compact records (ADR-0734 point 8). `test-hooks`
/// for a dependent crate's tests; `cfg(test)` items do not exist across a
/// crate boundary.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn with_column_decode_fault<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            DECODE_FAULT.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(DECODE_FAULT.with(|cell| cell.replace(true)));
    f()
}

#[cfg(test)]
mod tests;
