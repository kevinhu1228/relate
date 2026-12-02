//! The column source over row-group tables (ADR-0734 step 30): one
//! [`RowGroupTable`] per checkpoint part, served per row group — the group's
//! id range, a decoded typed [`Column`] for a key, and the group's zone
//! (min, max, null count) read from the file's own statistics. Decoded
//! groups live in a byte-bounded cache, so a key that is Int-promoted in one
//! part and residual or another type in a second is answered for each part
//! correctly, and reading one group at a time never holds a whole column. A
//! part's zone vector and its groups' id lists are decoded once and cached
//! beside the groups, charged the same way.
//!
//! The source owns no graph and no dispatch: the loader, the batched read and
//! the operator variants (ADR-0734 points 3 and 8) build on it. Its retained
//! bytes — the sealed files' compressed chunks plus the decoded cache — are
//! what `Graph::structure_bytes` counts once a source is attached (point 9).
//!
//! The source answers only for ids unchanged since attach (point 6): it is
//! stamped with its base timestamp, and every commit feeds it the ids it
//! wrote or deleted. A serving check (`serves_batch`, `unserved`) gates each
//! columnar path, so such an id comes from the compact or live tier and its
//! row group is never zone-skipped or zone-folded.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};

use relate_core::{Error, NodeId, Result, Value};

use crate::exec::chunk::{Column, ColumnData, ColumnZone, NullBitmap};
use crate::graph::StreamedGroup;

use super::row_group::{GroupMeta, GroupZone, PromotedKind, RowGroupTable, RowPatch};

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

/// The row-group column source: every part's table, the serving gate the
/// commit feed stamps, and one bounded cache of decoded group columns shared
/// across parts.
pub(crate) struct ColumnSource {
    /// The parts, one table each. The seal swaps a rewritten part in by
    /// replacing this vector's `Arc` under the write lock, so a reader that
    /// took a snapshot keeps the base it started with and never sees a mix
    /// of pre- and post-seal chunks.
    tables: RwLock<Arc<Vec<Option<Arc<RowGroupTable>>>>>,
    /// Every promoted key any part carries, one entry per distinct name —
    /// the set the readers merge with the residual compact record
    /// (ADR-0734 point 7). Per-(part, key) presence stays `carries`'s
    /// answer; this is only the union of names.
    keys: Vec<Arc<str>>,
    budget: u64,
    /// The base snapshot this source answers FROM — the checkpoint's commit
    /// timestamp at attach (ADR-0734 point 6). A read below it predates the
    /// source's rows, so the source declines.
    base_ts: u64,
    /// The delta: the ids a commit wrote or deleted since the base was
    /// last sealed, each stamped with the commit timestamp that marked it
    /// (ADR-0734 point 6). Such an id answers from the compact or live
    /// tier, never from the base columns, and a row group holding one is
    /// never zone-skipped or zone-folded. Appended once per commit inside
    /// the publication close, before the commit timestamp becomes visible;
    /// an aborted write never reaches it. The stamp is what lets a seal
    /// drop exactly the entries it folded: an id a later commit re-marked
    /// carries a newer stamp and stays in the delta.
    dirty: RwLock<Arc<HashMap<NodeId, u64>>>,
    /// Whether any commit has marked an id: the one fact the read fast paths
    /// load while the delta is empty, so an unchanged store pays no lock.
    dirty_present: AtomicBool,
    cache: Mutex<GroupCache>,
    /// The zone vectors, one per `(part, key)`: the file's whole statistics
    /// table decoded once, so every group's zone lookup reads the vector
    /// instead of re-decoding it.
    zones: Mutex<MetaCache<(usize, String), GroupZone>>,
    /// The ascending id lists, one per `(part, group)`: decoded once for the
    /// batched read's per-id binary search.
    group_ids: Mutex<MetaCache<(usize, usize), i64>>,
}

/// A decoded metadata cache: each entry decoded once and charged by its
/// entries' bytes, so the zone vectors and group id lists are retained under
/// the source's memory charge rather than re-read per batch.
struct MetaCache<K, V> {
    entries: HashMap<K, (Arc<Vec<V>>, u64)>,
    bytes: u64,
}

impl<K, V> Default for MetaCache<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
        }
    }
}

impl<K: Eq + std::hash::Hash, V> MetaCache<K, V> {
    fn get(&self, key: &K) -> Option<Arc<Vec<V>>> {
        self.entries.get(key).map(|(values, _)| Arc::clone(values))
    }

    fn insert(&mut self, key: K, values: Arc<Vec<V>>, size: u64) {
        if let Some((_, previous)) = self.entries.insert(key, (values, size)) {
            self.bytes = self.bytes.saturating_sub(previous);
        }
        self.bytes = self.bytes.saturating_add(size);
    }
}

// The test-side decode tallies: how many times a zone table and a group id
// column were read from the file. The zone-cache test proves each is decoded
// once across repeated batches (ADR-0734 point 4).
#[cfg(test)]
thread_local! {
    static ZONE_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static GROUP_ID_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// One streamed group's transient bytes (its ids and decoded columns),
    /// high-water marked: the streaming build test reads it to show the
    /// builder holds one group whatever the row-group count.
    static STREAM_PEAK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take (and clear) the zone-table decode tally.
#[cfg(test)]
pub(super) fn take_zone_decodes() -> u64 {
    ZONE_DECODES.with(|decodes| decodes.replace(0))
}

/// Take (and clear) the streamed-group transient-bytes high-water mark.
#[cfg(test)]
pub(super) fn take_stream_peak() -> u64 {
    STREAM_PEAK.with(|peak| peak.replace(0))
}

#[cfg(test)]
fn note_stream_peak(bytes: u64) {
    STREAM_PEAK.with(|peak| peak.set(peak.get().max(bytes)));
}

/// Take (and clear) the group id column decode tally.
#[cfg(test)]
pub(super) fn take_group_id_decodes() -> u64 {
    GROUP_ID_DECODES.with(|decodes| decodes.replace(0))
}

#[cfg(test)]
fn note_zone_decode() {
    ZONE_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

#[cfg(test)]
fn note_group_id_decode() {
    GROUP_ID_DECODES.with(|decodes| decodes.set(decodes.get() + 1));
}

impl std::fmt::Debug for ColumnSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColumnSource")
            .field("parts", &self.tables().len())
            .field("budget", &self.budget)
            .finish_non_exhaustive()
    }
}

/// The decoded-group cache: an LRU keyed by `(part, key, group)`, bounded by
/// the source's byte budget.
#[derive(Default)]
struct GroupCache {
    entries: HashMap<CacheKey, Arc<Column>>,
    order: VecDeque<CacheKey>,
    bytes: u64,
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
    }
}

impl ColumnSource {
    /// A source over `tables` (one per part, any order) with a decoded-group
    /// cache of at most `budget` bytes, answering from the snapshot stamped
    /// `base_ts`. The cache is empty and no id is dirty until a read decodes
    /// a group and a commit marks one.
    pub(super) fn new(tables: Vec<RowGroupTable>, budget: u64, base_ts: u64) -> ColumnSource {
        let mut keys: Vec<Arc<str>> = Vec::new();
        for table in &tables {
            for name in table.column_names() {
                if !keys.iter().any(|key| &**key == name) {
                    keys.push(Arc::from(name));
                }
            }
        }
        ColumnSource {
            tables: RwLock::new(Arc::new(
                tables
                    .into_iter()
                    .map(|table| Some(Arc::new(table)))
                    .collect(),
            )),
            keys,
            budget,
            base_ts,
            dirty: RwLock::new(Arc::new(HashMap::new())),
            dirty_present: AtomicBool::new(false),
            cache: Mutex::new(GroupCache::default()),
            zones: Mutex::new(MetaCache::default()),
            group_ids: Mutex::new(MetaCache::default()),
        }
    }

    /// The installed parts — one `Arc` snapshot, so a read sees one base
    /// whatever a concurrent seal swaps in.
    fn tables(&self) -> Arc<Vec<Option<Arc<RowGroupTable>>>> {
        self.tables.read().unwrap().clone()
    }

    /// Feed the ids a commit wrote or deleted since attach — the publication
    /// close's serving-gate update (ADR-0734 point 6): the commit's rows
    /// arrive after their versions are visible in the compact records, and
    /// before the new commit timestamp becomes visible to readers, so a
    /// reader that resolves the new timestamp finds the ids already marked.
    /// An aborted write never reaches here.
    pub(crate) fn commit_dirty(&self, ts: u64, ids: &[NodeId]) {
        if ids.is_empty() {
            return;
        }
        let mut guard = self.dirty.write().unwrap();
        let map = Arc::make_mut(&mut *guard);
        for &id in ids {
            map.insert(id, ts);
        }
        self.dirty_present.store(true, AtomicOrdering::Release);
    }

    /// The delta's entries — each changed id with the commit timestamp that
    /// marked it — or empty when no commit changed a row since the base was
    /// last sealed. One relaxed-path load while none has, else one read
    /// lock and one `Arc` clone (the read never locks twice).
    pub(super) fn delta(&self) -> Vec<(NodeId, u64)> {
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return Vec::new();
        }
        let dirty = self.dirty.read().unwrap().clone();
        dirty.iter().map(|(&id, &ts)| (id, ts)).collect()
    }

    /// The delta's resident bytes: one id plus its stamp per entry — the
    /// term a sustained-write seal keeps bounded.
    pub(super) fn delta_bytes(&self) -> u64 {
        let entries = self.delta().len() as u64;
        entries.saturating_mul((std::mem::size_of::<NodeId>() + std::mem::size_of::<u64>()) as u64)
    }

    /// The delta's entry count.
    pub(super) fn delta_rows(&self) -> usize {
        self.delta().len()
    }

    /// Drop the entries of the rows a seal folded into the base: an entry a
    /// concurrent commit re-stamped keeps its newer stamp and stays — the
    /// base row it was folded with is older than that commit.
    pub(super) fn clear_delta(&self, sealed: &[(NodeId, u64)]) {
        if sealed.is_empty() {
            return;
        }
        let mut guard = self.dirty.write().unwrap();
        let map = Arc::make_mut(&mut *guard);
        for &(id, stamp) in sealed {
            if map.get(&id) == Some(&stamp) {
                map.remove(&id);
            }
        }
        self.dirty_present
            .store(!map.is_empty(), AtomicOrdering::Release);
    }

    /// Fold one part's committed delta rows into a rewritten part and swap
    /// it in (ADR-0734 point 6): the part's own groups are read, each
    /// patched row replaced by its committed cells (or dropped), and the
    /// rewritten table installed as one `Arc` swap — a concurrent reader
    /// keeps the base it started with. A part left with no rows keeps its
    /// slot but answers nothing; its cached decodes are dropped either way.
    pub(super) fn seal_part(&self, part: usize, patches: &HashMap<NodeId, RowPatch>) -> Result<()> {
        let rewritten = {
            let tables = self.tables();
            part_table(&tables, part)?.rewrite(patches)?
        };
        {
            let mut guard = self.tables.write().unwrap();
            let mut next: Vec<Option<Arc<RowGroupTable>>> = guard.iter().cloned().collect();
            match rewritten {
                Some(rewritten) => next[part] = Some(Arc::new(rewritten)),
                None => next[part] = None,
            }
            *guard = Arc::new(next);
        }
        *self.cache.lock().unwrap() = GroupCache::default();
        *self.zones.lock().unwrap() = MetaCache::default();
        *self.group_ids.lock().unwrap() = MetaCache::default();
        Ok(())
    }

    /// Whether the source may answer every id at `ts` — the scan column's and
    /// the aggregate fold's whole-batch serving check: a read below the base
    /// snapshot, or any id a commit changed since attach, declines the batch.
    pub(super) fn serves_batch(&self, ts: u64, ids: &[NodeId]) -> bool {
        if ts < self.base_ts {
            return false;
        }
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return true;
        }
        let dirty = self.dirty.read().unwrap();
        !ids.iter().any(|id| dirty.contains_key(id))
    }

    /// The positions in `ids` the source may no longer answer at `ts` — a
    /// read below the base snapshot declines every position; otherwise the
    /// ids a commit changed since attach. The batched read hands exactly
    /// these to the compact or live tier.
    pub(super) fn unserved(&self, ts: u64, ids: &[NodeId]) -> Vec<usize> {
        if ts < self.base_ts {
            return (0..ids.len()).collect();
        }
        if !self.dirty_present.load(AtomicOrdering::Acquire) {
            return Vec::new();
        }
        let dirty = self.dirty.read().unwrap();
        ids.iter()
            .enumerate()
            .filter(|&(_, id)| dirty.contains_key(id))
            .map(|(index, _)| index)
            .collect()
    }

    /// How many parts the source holds.
    pub(super) fn parts(&self) -> usize {
        self.tables().len()
    }

    /// The part's promoted columns, in the part's write order.
    pub(super) fn part_columns(&self, part: usize) -> Vec<(String, PromotedKind)> {
        self.tables()
            .get(part)
            .and_then(|table| table.as_ref())
            .map(|table| table.columns().to_vec())
            .unwrap_or_default()
    }

    /// The part holding `id`'s row group — the id's part for a source-wide
    /// key-promotion question.
    pub(super) fn part_of(&self, id: NodeId) -> Option<usize> {
        self.group_of(id).map(|(part, _)| part)
    }

    /// Whether the source holds `id`'s row and still serves it at `ts` — the
    /// covered row a streamed builder skips in its compact fallback. A row a
    /// commit wrote or deleted since attach, and every row of a read below
    /// the base snapshot, is not covered. A gap inside a group's id lane is
    /// covered here; the compact row lookup settles whether the node exists.
    pub(super) fn covers(&self, ts: u64, id: NodeId) -> bool {
        self.group_of(id).is_some() && self.serves_batch(ts, std::slice::from_ref(&id))
    }

    /// One part's row groups — each group's id range and row count.
    pub(super) fn groups(&self, part: usize) -> Option<Vec<GroupMeta>> {
        self.tables()
            .get(part)
            .and_then(|table| table.as_ref())
            .map(|table| table.groups().to_vec())
    }

    /// Stream every part's row groups (ADR-0734 point 8's builder view):
    /// each group's ascending ids beside its promoted columns, decoded for
    /// the group alone and dropped after the visit. No group enters the
    /// cache, so a whole-population builder holds one group at a time
    /// whatever the row-group count. The parts come from one snapshot, so a
    /// concurrent seal never mixes two bases under the visitor.
    pub(super) fn stream_rows(&self, visit: &mut impl FnMut(&StreamedGroup<'_>)) -> Result<()> {
        let tables = self.tables();
        for table in tables.iter().flatten() {
            let names: Vec<String> = table.column_names().map(str::to_owned).collect();
            // One zone vector per carried key, decoded transiently for the
            // part (never entering the shared metadata cache).
            let zones: Vec<Option<Vec<GroupZone>>> = names
                .iter()
                .map(|name| match table.column_kind(name) {
                    Some(_) => table.group_stats(name).map(Some),
                    None => Ok(None),
                })
                .collect::<Result<Vec<_>>>()?;
            for (group, _) in table.groups().iter().enumerate() {
                let ids = table.group_ids(group)?;
                let mut columns = Vec::with_capacity(names.len());
                for (name, zones) in names.iter().zip(&zones) {
                    let Some(kind) = table.column_kind(name) else {
                        continue;
                    };
                    let zone = zones
                        .as_ref()
                        .and_then(|zones| zones.get(group))
                        .ok_or_else(|| {
                            Error::storage(format!("row group {group} of {name:?} has no zone"))
                        })?;
                    let values = table.read_group(name, group)?;
                    columns.push((name.clone(), build_column(kind, &values, zone)?));
                }
                #[cfg(test)]
                note_stream_peak(stream_bytes(&ids, &columns));
                visit(&StreamedGroup::new(&ids, &columns));
            }
        }
        Ok(())
    }

    /// The type `key` is promoted as in `part`, or `None` when the key is
    /// residual in that part. The answer is per (part, key): the same key may
    /// be a different type, or residual, in another part.
    pub(super) fn carries(&self, part: usize, key: &str) -> Option<PromotedKind> {
        part_table(&self.tables(), part).ok()?.column_kind(key)
    }

    /// The promoted keys the source carries — the distinct names any part
    /// promotes — and the set a node read merges with its residual compact
    /// record. Empty when every part is residual.
    pub(super) fn keys(&self) -> &[Arc<str>] {
        &self.keys
    }

    /// Whether any part promotes `key` — the guard that keeps an unpromoted
    /// key's point read off the group lookup.
    pub(super) fn holds_key(&self, key: &str) -> bool {
        self.keys.iter().any(|promoted| &**promoted == key)
    }

    /// One group's zone (min, max, null count) for `key`, read from the
    /// file's statistics — no column data is decoded. `None` when the part
    /// does not carry the key.
    pub(super) fn zone(&self, part: usize, key: &str, group: usize) -> Result<Option<GroupZone>> {
        let tables = self.tables();
        let table = part_table(&tables, part)?;
        if table.column_kind(key).is_none() {
            return Ok(None);
        }
        Ok(self.zone_vector(part, key)?.get(group).cloned())
    }

    /// The part's whole zone vector for `key`, decoded from the file's
    /// statistics once and cached: every group's zone lookup reads this
    /// vector instead of re-decoding the zone table.
    fn zone_vector(&self, part: usize, key: &str) -> Result<Arc<Vec<GroupZone>>> {
        let cache_key = (part, key.to_owned());
        if let Some(hit) = self.zones.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let tables = self.tables();
        let zones = Arc::new(part_table(&tables, part)?.group_stats(key)?);
        #[cfg(test)]
        note_zone_decode();
        let size = zone_bytes(&zones);
        self.zones
            .lock()
            .unwrap()
            .insert(cache_key, Arc::clone(&zones), size);
        Ok(zones)
    }

    /// One group's ascending node ids, decoded once per `(part, group)` and
    /// cached for the batched read's per-id binary search.
    fn group_id_list(&self, part: usize, group: usize) -> Result<Arc<Vec<i64>>> {
        let cache_key = (part, group);
        if let Some(hit) = self.group_ids.lock().unwrap().get(&cache_key) {
            return Ok(hit);
        }
        let tables = self.tables();
        let ids = Arc::new(part_table(&tables, part)?.group_ids(group)?);
        #[cfg(test)]
        note_group_id_decode();
        let size = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
        self.group_ids
            .lock()
            .unwrap()
            .insert(cache_key, Arc::clone(&ids), size);
        Ok(ids)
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
        let tables = self.tables();
        for (index, &id) in ids.iter().enumerate() {
            match group_in(&tables, id) {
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
                .and_then(|groups| groups.get(index).copied())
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
        let tables = self.tables();
        let values = part_table(&tables, part)?.read_group(key, group)?;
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

    /// The source's retained bytes: the parts' compressed chunks plus every
    /// decoded cache — the charge `Graph::structure_bytes` folds in.
    pub(crate) fn structure_bytes(&self) -> u64 {
        let compressed: u64 = self
            .tables()
            .iter()
            .flatten()
            .map(|table| table.file_bytes())
            .sum();
        compressed.saturating_add(self.decoded_bytes())
    }

    /// Every decoded cache's resident bytes: the group columns, the zone
    /// vectors and the group id lists. The memory charge counts this term, so
    /// a metadata decode is charged like a group decode.
    pub(super) fn decoded_bytes(&self) -> u64 {
        self.cache_bytes()
            .saturating_add(self.zone_cache_bytes())
            .saturating_add(self.group_id_cache_bytes())
    }

    /// The decoded group columns' resident bytes.
    pub(super) fn cache_bytes(&self) -> u64 {
        self.cache.lock().unwrap().bytes
    }

    /// The cached zone vectors' resident bytes.
    fn zone_cache_bytes(&self) -> u64 {
        self.zones.lock().unwrap().bytes
    }

    /// The cached group id lists' resident bytes.
    fn group_id_cache_bytes(&self) -> u64 {
        self.group_ids.lock().unwrap().bytes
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
        let tables = self.tables();
        let mut buckets: BTreeMap<(usize, usize), Vec<(usize, NodeId)>> = BTreeMap::new();
        let mut uncovered = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            match group_in(&tables, id) {
                Some((part, group))
                    if tables
                        .get(part)
                        .and_then(|table| table.as_ref())
                        .is_some_and(|table| table.column_kind(key).is_some()) =>
                {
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
            let group_ids = self.group_id_list(*part, *group)?;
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
        let tables = self.tables();
        for &id in ids {
            if let Some(group) = group_in(&tables, id) {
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
    /// part's group id ranges, latest part first (an overlap between parts
    /// resolves to the later row, as restore does). A gap inside the lane
    /// still names its group here — the row lookup settles presence.
    fn group_of(&self, id: NodeId) -> Option<(usize, usize)> {
        group_in(&self.tables(), id)
    }
}

/// The `(part, group)` whose id lane holds `id` over one snapshot.
fn group_in(tables: &[Option<Arc<RowGroupTable>>], id: NodeId) -> Option<(usize, usize)> {
    for (part, table) in tables.iter().enumerate().rev() {
        let Some(table) = table else { continue };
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

/// One part of an `Arc` snapshot, or the typed out-of-range error.
fn part_table(tables: &[Option<Arc<RowGroupTable>>], part: usize) -> Result<&RowGroupTable> {
    tables
        .get(part)
        .and_then(|table| table.as_deref())
        .ok_or_else(|| Error::storage(format!("column source part {part} is gone")))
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

/// A zone vector's retained heap: one zone struct per row group plus the
/// string bounds' bytes. The metadata cache's charge is counted in these.
fn zone_bytes(zones: &[GroupZone]) -> u64 {
    let slots = (zones.len() as u64).saturating_mul(std::mem::size_of::<GroupZone>() as u64);
    zones.iter().fold(slots, |bytes, zone| {
        bytes
            .saturating_add(zone_value_bytes(&zone.min))
            .saturating_add(zone_value_bytes(&zone.max))
    })
}

/// A zone bound's retained heap: a string bound's bytes plus the value slot.
fn zone_value_bytes(value: &Option<Value>) -> u64 {
    match value {
        Some(Value::String(text)) => {
            (std::mem::size_of::<Value>() as u64).saturating_add(text.len() as u64)
        }
        Some(_) => std::mem::size_of::<Value>() as u64,
        None => 0,
    }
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

/// One streamed group's transient heap: its id vector plus its decoded
/// columns. The streaming build test's high-water mark is counted in these.
#[cfg(test)]
fn stream_bytes(ids: &[i64], columns: &[(String, Column)]) -> u64 {
    let ids_bytes = (ids.len() as u64).saturating_mul(std::mem::size_of::<i64>() as u64);
    columns.iter().fold(ids_bytes, |bytes, (_, column)| {
        bytes.saturating_add(column_bytes(column))
    })
}

#[cfg(test)]
mod columnar_agg_tests;
#[cfg(test)]
mod serving_gate_tests;
// The source's test helpers are shared with the sibling reader suite.
#[cfg(test)]
pub(super) mod tests;
