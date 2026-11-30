//! The column source over row-group tables (ADR-0734 step 30): one
//! [`RowGroupTable`] per checkpoint part, served per row group — the group's
//! id range, a decoded typed [`Column`] for a key, and the group's zone
//! (min, max, null count) read from the file's own statistics. Decoded
//! groups live in a byte-bounded cache, so a key that is Int-promoted in one
//! part and residual or another type in a second is answered for each part
//! correctly, and reading one group at a time never holds a whole column.
//!
//! The source owns no graph and no dispatch: the loader, the batched read and
//! the operator variants (ADR-0734 points 3 and 8) build on it. Its retained
//! bytes — the sealed files' compressed chunks plus the decoded cache — are
//! what `Graph::structure_bytes` counts once a source is attached (point 9).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use relate_core::{Error, NodeId, Result, Value};

use crate::exec::chunk::{Column, ColumnData, ColumnZone, NullBitmap};

use super::row_group::{GroupMeta, GroupZone, PromotedKind, RowGroupTable};

/// One decoded group is cached under its `(part, key, group)`.
type CacheKey = (usize, String, usize);

/// A batch's ids grouped by the row group that holds them, with the program
/// keys' zones (ADR-0734 point 4): the positions in the batch and one zone per
/// key, in the program's key order. `None` in `zones` means the part does not
/// carry that key — no fact, so the group is never skipped.
pub(crate) struct GroupZones {
    pub(crate) indices: Vec<usize>,
    pub(crate) zones: Vec<Option<ColumnZone>>,
    /// The group's row count as the part records it — the count a zone fold
    /// answers with when the batch's indices cover the whole group.
    pub(crate) rows: usize,
}

/// The row-group column source: every part's table and one bounded cache of
/// decoded group columns shared across parts.
pub(crate) struct ColumnSource {
    tables: Vec<RowGroupTable>,
    budget: u64,
    cache: Mutex<GroupCache>,
}

impl std::fmt::Debug for ColumnSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColumnSource")
            .field("parts", &self.tables.len())
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

/// The decoded-group cache: an LRU keyed by `(part, key, group)`, bounded by
/// the source's byte budget. `peak` is the high-water mark the
/// length-independence test reads.
#[derive(Default)]
struct GroupCache {
    entries: HashMap<CacheKey, Arc<Column>>,
    order: VecDeque<CacheKey>,
    bytes: u64,
    peak: u64,
}

impl GroupCache {
    /// A hit, refreshing the entry's LRU position.
    fn get(&mut self, key: &CacheKey) -> Option<Arc<Column>> {
        let hit = self.entries.get(key)?.clone();
        if let Some(position) = self.order.iter().position(|queued| queued == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    /// Cache a freshly decoded group. An entry larger than the whole budget
    /// is served but never retained (the caller holds it), so the resident
    /// bytes can never pass the budget; otherwise the oldest entries are
    /// evicted until it fits.
    fn insert(&mut self, key: CacheKey, column: Arc<Column>, size: u64, budget: u64) {
        if size > budget {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(column_bytes(&previous));
            if let Some(position) = self.order.iter().position(|queued| queued == &key) {
                self.order.remove(position);
            }
        }
        while self.bytes.saturating_add(size) > budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(column_bytes(&evicted));
            }
        }
        self.entries.insert(key.clone(), column);
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(size);
        self.peak = self.peak.max(self.bytes);
    }
}

impl ColumnSource {
    /// A source over `tables` (one per part, any order) with a decoded-group
    /// cache of at most `budget` bytes. The cache is empty until a read
    /// decodes a group.
    pub(super) fn new(tables: Vec<RowGroupTable>, budget: u64) -> ColumnSource {
        ColumnSource {
            tables,
            budget,
            cache: Mutex::new(GroupCache::default()),
        }
    }

    /// How many parts the source holds.
    pub(super) fn parts(&self) -> usize {
        self.tables.len()
    }

    /// One part's row groups — each group's id range and row count.
    pub(super) fn groups(&self, part: usize) -> Option<&[GroupMeta]> {
        self.tables.get(part).map(RowGroupTable::groups)
    }

    /// The type `key` is promoted as in `part`, or `None` when the key is
    /// residual in that part. The answer is per (part, key): the same key may
    /// be a different type, or residual, in another part.
    pub(super) fn carries(&self, part: usize, key: &str) -> Option<PromotedKind> {
        self.tables.get(part)?.column_kind(key)
    }

    /// One group's zone (min, max, null count) for `key`, read from the
    /// file's statistics — no column data is decoded. `None` when the part
    /// does not carry the key.
    pub(super) fn zone(&self, part: usize, key: &str, group: usize) -> Result<Option<GroupZone>> {
        let table = self.part(part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        Ok(table.group_stats(key)?.into_iter().nth(group))
    }

    /// The batch's ids bucketed by the row group that holds them, with the
    /// zones of `keys` for each bucket (ADR-0734 point 4): every touched
    /// group's positions in `ids`, in first-touch order, and one zone per key
    /// read from the file's statistics — no column data is decoded. An id no
    /// part holds collects into one trailing bucket with no zones (never
    /// skipped).
    pub(super) fn zone_groups(&self, ids: &[NodeId], keys: &[&str]) -> Result<Vec<GroupZones>> {
        let mut order: Vec<(usize, usize)> = Vec::new();
        let mut buckets: BTreeMap<(usize, usize), Vec<usize>> = BTreeMap::new();
        let mut ungrouped: Vec<usize> = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            match self.group_of(id) {
                Some(group) => {
                    if !buckets.contains_key(&group) {
                        order.push(group);
                    }
                    buckets.entry(group).or_default().push(index);
                }
                None => ungrouped.push(index),
            }
        }
        let mut out = Vec::with_capacity(order.len() + usize::from(!ungrouped.is_empty()));
        for group in order {
            let (part, index) = group;
            let mut zones = Vec::with_capacity(keys.len());
            for key in keys {
                zones.push(
                    self.zone(part, key, index)?
                        .map(|zone| ColumnZone::from_stats(zone.null_count, zone.min, zone.max)),
                );
            }
            let rows = self
                .groups(part)
                .and_then(|groups| groups.get(index))
                .map_or(0, |meta| meta.rows);
            out.push(GroupZones {
                indices: buckets
                    .remove(&group)
                    .expect("a bucket exists for every ordered group"),
                zones,
                rows,
            });
        }
        if !ungrouped.is_empty() {
            out.push(GroupZones {
                rows: ungrouped.len(),
                indices: ungrouped,
                zones: vec![None; keys.len()],
            });
        }
        Ok(out)
    }

    /// One group's decoded typed column for `key`, zone seeded from the
    /// file's statistics, served from the bounded cache when a prior read
    /// decoded the same `(part, key, group)`. `None` when the part does not
    /// carry the key.
    pub(super) fn column(
        &self,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Arc<Column>>> {
        let Some(kind) = self.carries(part, key) else {
            return Ok(None);
        };
        let cache_key: CacheKey = (part, key.to_owned(), group);
        if let Some(hit) = self.cache.lock().unwrap().get(&cache_key) {
            return Ok(Some(hit));
        }
        let table = self.part(part)?;
        let values = table.read_group(key, group)?;
        let Some(zone) = self.zone(part, key, group)? else {
            return Err(Error::storage(format!(
                "row group {group} of {key:?} has no zone in part {part}"
            )));
        };
        let column = Arc::new(build_column(kind, &values, &zone)?);
        let size = column_bytes(&column);
        self.cache
            .lock()
            .unwrap()
            .insert(cache_key, Arc::clone(&column), size, self.budget);
        Ok(Some(column))
    }

    /// The source's retained bytes: the parts' compressed chunks plus the
    /// decoded cache — the charge `Graph::structure_bytes` folds in.
    pub(crate) fn structure_bytes(&self) -> u64 {
        let compressed: u64 = self.tables.iter().map(RowGroupTable::file_bytes).sum();
        compressed.saturating_add(self.cache.lock().unwrap().bytes)
    }

    /// The decoded cache's resident bytes.
    pub(super) fn cache_bytes(&self) -> u64 {
        self.cache.lock().unwrap().bytes
    }

    /// The decoded cache's high-water mark.
    pub(super) fn peak_bytes(&self) -> u64 {
        self.cache.lock().unwrap().peak
    }

    /// The group-aware batched read (ADR-0734 point 3): scatter `key`'s value
    /// for each id into `out[i]`, whatever the id order or repeats. Ids are
    /// grouped by row group, each touched `(group, key)` decoded once (through
    /// the cache), and every id's row found by a binary search of its group's
    /// once-decoded id list. The returned indices are the ids the source
    /// cannot answer — an id no part holds, a gap inside a group's lane, or a
    /// part where `key` is residual — so the caller falls back to the compact
    /// records for exactly those.
    pub(super) fn read_into(
        &self,
        ids: &[NodeId],
        key: &str,
        out: &mut [Option<Value>],
    ) -> Result<Vec<usize>> {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for the columnar read"
        );
        out.fill(None);
        let mut buckets: BTreeMap<(usize, usize), Vec<(usize, NodeId)>> = BTreeMap::new();
        let mut uncovered = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            match self.group_of(id) {
                Some((part, group)) if self.carries(part, key).is_some() => {
                    buckets.entry((part, group)).or_default().push((index, id));
                }
                _ => uncovered.push(index),
            }
        }
        for ((part, group), members) in &buckets {
            let column = self.column(*part, key, *group)?.ok_or_else(|| {
                Error::storage(format!(
                    "column source carries {key:?} in part {part} but decoded no column"
                ))
            })?;
            let group_ids = self.part(*part)?.group_ids(*group)?;
            for (index, id) in members {
                match group_ids.binary_search(id) {
                    Ok(row) => out[*index] = present(column.value_at(row)),
                    Err(_) => uncovered.push(*index),
                }
            }
        }
        uncovered.sort_unstable();
        Ok(uncovered)
    }

    /// The columnar scan's chunk constructor (ADR-0734 point 3): one typed
    /// [`Column`] for a batch `ids` in order, gathered from the decoded group
    /// columns, with the zone unioned from the touched groups' file statistics
    /// instead of folded over the gathered buffer. `Ok(None)` when the source
    /// cannot answer the whole batch (an id it does not hold, or a part where
    /// `key` is residual), so the caller builds the column from the compact
    /// records; a decode failure is the typed error it is.
    pub(super) fn chunk_column(&self, ids: &[NodeId], key: &str) -> Result<Option<Column>> {
        let mut values = vec![None; ids.len()];
        if !self.read_into(ids, key, &mut values)?.is_empty() {
            return Ok(None);
        }
        let zone = self.stats_zone(ids, key)?;
        let owned: Vec<Value> = values
            .into_iter()
            .map(|value| value.unwrap_or(Value::Null))
            .collect();
        Ok(Some(Column::from_values_with_zone(&owned, zone)))
    }

    /// The zone the decoded groups the `ids` touch describe, from their own
    /// statistics: the null counts summed and the non-null bounds unioned.
    /// Bounds that do not order against each other (a key of two kinds across
    /// parts) void to none, the same no-estimate rule the fold keeps.
    fn stats_zone(&self, ids: &[NodeId], key: &str) -> Result<ColumnZone> {
        let mut touched: BTreeSet<(usize, usize)> = BTreeSet::new();
        for &id in ids {
            if let Some(group) = self.group_of(id) {
                touched.insert(group);
            }
        }
        let mut null_count = 0u64;
        let mut min: Option<Value> = None;
        let mut max: Option<Value> = None;
        let mut ordered = true;
        for (part, group) in touched {
            let Some(zone) = self.zone(part, key, group)? else {
                continue;
            };
            null_count = null_count.saturating_add(zone.null_count);
            if let (Some(low), Some(high)) = (zone.min, zone.max) {
                min = Some(match min {
                    None => low,
                    Some(current) => match current.compare(&low) {
                        Some(Ordering::Greater) => low,
                        Some(_) => current,
                        None => {
                            ordered = false;
                            current
                        }
                    },
                });
                max = Some(match max {
                    None => high,
                    Some(current) => match current.compare(&high) {
                        Some(Ordering::Less) => high,
                        Some(_) => current,
                        None => {
                            ordered = false;
                            current
                        }
                    },
                });
            }
        }
        Ok(if ordered {
            ColumnZone::from_stats(null_count, min, max)
        } else {
            ColumnZone::from_stats(null_count, None, None)
        })
    }

    /// The `(part, group)` whose id lane holds `id`: a binary search of each
    /// part's group id ranges, latest part first (a legacy overlap resolves to
    /// the later row, as restore does). A gap inside the lane still names its
    /// group here — the row lookup settles presence.
    fn group_of(&self, id: NodeId) -> Option<(usize, usize)> {
        for (part, table) in self.tables.iter().enumerate().rev() {
            let groups = table.groups();
            let group = groups.partition_point(|meta| meta.id_max < id);
            if let Some(meta) = groups.get(group) {
                if id >= meta.id_min {
                    return Some((part, group));
                }
            }
        }
        None
    }

    fn part(&self, part: usize) -> Result<&RowGroupTable> {
        self.tables
            .get(part)
            .ok_or_else(|| Error::storage(format!("column source part {part} is out of range")))
    }
}

/// Build one decoded group column: the typed buffer and null bitmap from the
/// decoded values, the zone from the file's statistics rather than a fold.
fn build_column(kind: PromotedKind, values: &[Option<Value>], zone: &GroupZone) -> Result<Column> {
    let mut nulls = NullBitmap::new(values.len());
    let data = match kind {
        PromotedKind::Int => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Int(int)) => buffer.push(*int),
                    None => {
                        nulls.set(row);
                        buffer.push(0);
                    }
                    Some(other) => return Err(broken_column("Int", row, other)),
                }
            }
            ColumnData::Int(buffer)
        }
        PromotedKind::Float => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Float(float)) => buffer.push(*float),
                    None => {
                        nulls.set(row);
                        buffer.push(0.0);
                    }
                    Some(other) => return Err(broken_column("Float", row, other)),
                }
            }
            ColumnData::Float(buffer)
        }
        PromotedKind::Utf8 => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::String(text)) => buffer.push(Arc::clone(text)),
                    None => {
                        nulls.set(row);
                        buffer.push(Arc::from(""));
                    }
                    Some(other) => return Err(broken_column("Utf8", row, other)),
                }
            }
            ColumnData::Utf8(buffer)
        }
        PromotedKind::Bool => {
            let mut buffer = Vec::with_capacity(values.len());
            for (row, value) in values.iter().enumerate() {
                match value {
                    Some(Value::Bool(flag)) => buffer.push(*flag),
                    None => {
                        nulls.set(row);
                        buffer.push(false);
                    }
                    Some(other) => return Err(broken_column("Bool", row, other)),
                }
            }
            ColumnData::Bool(buffer)
        }
    };
    let zone = ColumnZone::from_stats(zone.null_count, zone.min.clone(), zone.max.clone());
    Ok(Column::from_parts_with_zone(nulls, data, zone))
}

/// A decoded cell as an absent-or-present property value: the column's null
/// slot is an absent property (`None`), never a read-through to a default.
fn present(value: Value) -> Option<Value> {
    if value.is_null() {
        None
    } else {
        Some(value)
    }
}

/// A decoded value that does not fit the column's promoted type: a broken
/// column, never a silent coercion.
fn broken_column(kind: &str, row: usize, value: &Value) -> Error {
    Error::storage(format!(
        "a {kind} column decoded {value:?} in row {row} — a broken column"
    ))
}

/// A decoded column's retained heap: the struct, the null bitmap's words,
/// and the typed buffer (string bytes included). The cache's budget and
/// charge are counted in these bytes.
fn column_bytes(column: &Column) -> u64 {
    let rows = column.len() as u64;
    let mut bytes = std::mem::size_of::<Column>() as u64;
    bytes = bytes.saturating_add(rows.div_ceil(u64::BITS as u64).saturating_mul(8));
    let data = match column.data() {
        ColumnData::Int(ints) => (ints.len() as u64).saturating_mul(8),
        ColumnData::Float(floats) => (floats.len() as u64).saturating_mul(8),
        ColumnData::Bool(bools) => bools.len() as u64,
        ColumnData::Utf8(strings) => strings
            .iter()
            .map(|text| (std::mem::size_of::<Arc<str>>() as u64).saturating_add(text.len() as u64))
            .sum(),
        ColumnData::Value(values) => {
            (values.len() as u64).saturating_mul(std::mem::size_of::<Value>() as u64)
        }
    };
    bytes.saturating_add(data)
}

#[cfg(test)]
mod columnar_agg_tests;
#[cfg(test)]
mod tests;
