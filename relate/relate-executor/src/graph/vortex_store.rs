//! The Vortex row-group property store (ADR-0734), behind the default-off
//! `vortex-store` gate (ADR-0703): one column source per node part, built
//! at restore from the parquet-wide shards, whose decoded row groups feed
//! every read shape. ADR-0665's graph-built store — its builder and
//! whole-column decode caches — is retired: the column source is the one
//! store tier, so a store-on restore never builds a second copy of the
//! promoted columns.
//!
//! The source's retained bytes are charged to the memory counter and
//! folded into `structure_bytes`, and a commit's changed ids reach its
//! serving gate through the publication feed. The set and aggregate shapes
//! do not route through a store arm (ADR-0734 point 3): equality seeks run
//! through the lazy postings and the aggregate ladder through the postings
//! walk and the scan.

use std::collections::{BTreeMap, HashMap};
#[cfg(feature = "test-hooks")]
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::{Arc, Mutex};

use arrow::record_batch::RecordBatch;
use relate_core::{Error, NodeId, Result, Value};

use super::{live_version, visible_version, Graph, StreamedGroup};

// The row-group column source (ADR-0734 step 30): built over RowGroupTables,
// charged and read by the loader and the per-group reads (steps 40-50).
mod column_source;
pub(crate) use column_source::{ColumnSource, GroupZones};
mod columns;
// The loader's column-batch hook (ADR-0734 point 2) seals parts into it.
mod row_group;

use row_group::{RowGroupTable, RowPatch};

/// The corrupt-chunk fault injection, used by a dependent crate's hard-error
/// tests (`test-hooks`).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub use row_group::with_column_decode_fault;

/// One row group per this many rows in the loader-sealed parts (ADR-0734
/// point 1), the measurement's `G`: pruning stays at row-group granularity
/// while the file grows only 2.5% beside the default writer's blocks.
const COLUMN_GROUP_ROWS: usize = 8192;

/// The row-group size the loader seals with: [`COLUMN_GROUP_ROWS`], or the
/// test override a dependent crate's tests set (`test-hooks`) so a test can
/// seal many small groups without staging 8192 rows each.
fn column_group_rows() -> usize {
    #[cfg(feature = "test-hooks")]
    if let Some(rows) = TEST_COLUMN_GROUP_ROWS.with(std::cell::Cell::get) {
        return rows;
    }
    COLUMN_GROUP_ROWS
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_COLUMN_GROUP_ROWS: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// Run `f` with the loader sealing row groups of `rows` rows — the
/// `test-hooks` seam for a dependent crate's tests (`cfg(test)` items do not
/// exist across a crate boundary).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn with_column_group_rows<T>(rows: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_COLUMN_GROUP_ROWS.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TEST_COLUMN_GROUP_ROWS.with(|cell| cell.replace(Some(rows))));
    f()
}

/// The decoded-group cache's byte budget (ADR-0734 point 9): one bounded
/// cache over every part, so a read never holds a whole column and the
/// retained bytes are charged. Sized for a handful of decoded groups; the
/// read nodes that grow the access pattern revisit it.
const COLUMN_DECODE_CACHE_BUDGET: u64 = 1 << 23;

/// The loader's staged row-group tables (ADR-0734 point 2): one per node
/// part, pushed as the restore decodes the part and sealed into the
/// [`ColumnSource`] at `finish_restore`.
#[derive(Default)]
pub(crate) struct PendingColumnParts {
    tables: Mutex<Vec<RowGroupTable>>,
}

impl std::fmt::Debug for PendingColumnParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingColumnParts")
            .field("tables", &self.tables.lock().unwrap().len())
            .finish()
    }
}

impl PendingColumnParts {
    fn push(&self, table: RowGroupTable) {
        self.tables.lock().unwrap().push(table);
    }

    fn is_empty(&self) -> bool {
        self.tables.lock().unwrap().is_empty()
    }

    fn take(&self) -> Vec<RowGroupTable> {
        std::mem::take(&mut *self.tables.lock().unwrap())
    }
}

impl Graph {
    /// Attach the row-group column source (ADR-0734) to this graph. The
    /// source's retained bytes — its parts' compressed chunks plus its
    /// decoded cache — are charged to the memory counter, and
    /// `structure_bytes` folds the same term in, so `recompute_used`
    /// reproduces the charge. First attach wins; a second call leaves the
    /// installed source untouched and returns `false`.
    ///
    /// The source's promoted key names are interned here: a store-on
    /// restore may leave them out of the compact records, so no property
    /// row interns them, and every `kid`-keyed read (the `PropStore` seam,
    /// an index recheck, a copy-on-write) must still resolve its name.
    #[doc(hidden)]
    pub(crate) fn attach_column_source(&self, source: Arc<ColumnSource>) -> bool {
        if self.column_source.set(source).is_err() {
            return false;
        }
        for key in self.promoted_keys() {
            self.interner.intern(key);
        }
        self.charge(self.column_source_structure_bytes() as i64);
        true
    }

    /// The attached column source's promoted key names — the set every
    /// restored row's materialization, key set and point read merge with
    /// the residual compact record (ADR-0734 points 7-8). Empty when no
    /// source is attached.
    fn promoted_keys(&self) -> &[Arc<str>] {
        self.column_source.get().map_or(&[], |source| source.keys())
    }

    /// The attached column source's retained bytes, or zero when none is
    /// attached — the term [`Graph::structure_bytes`] composes.
    pub(crate) fn column_source_structure_bytes(&self) -> u64 {
        self.column_source
            .get()
            .map_or(0, |source| source.structure_bytes())
    }

    /// The group-aware batched property read over an attached column source
    /// (ADR-0734 point 3). Answers `true` when a source is attached: `out` is
    /// then scattered from the decoded group columns, the ids the source
    /// cannot answer falling back to the compact records (`kid`'s). An id a
    /// commit wrote or deleted since attach, and every id of a read below the
    /// source's base snapshot, is cleared and handed to that fallback (point
    /// 5) — the base columns no longer speak for them. Answers `false` — the
    /// whole batch left to the caller's store/compact path — when no source is
    /// attached. A decode failure is the typed storage error it is
    /// (ADR-0734 point 8): the loader dropped the promoted keys from the
    /// compact records, so a decline would answer them absent. Every decode's
    /// cache growth is charged to the memory counter so `recompute_used`
    /// stays the oracle.
    pub(crate) fn columnar_point_batch(
        &self,
        ids: &[NodeId],
        key: &str,
        kid: Option<u32>,
        ts: u64,
        out: &mut [Option<Value>],
    ) -> Result<bool> {
        let Some(source) = self.column_source.get() else {
            return Ok(false);
        };
        let read = self.with_column_source_charge(source, || source.read_into(ids, key, out));
        let mut uncovered = read?;
        let unserved = source.unserved(ts, ids);
        for &index in &unserved {
            out[index] = None;
        }
        uncovered.extend(unserved);
        if let Some(kid) = kid {
            for index in uncovered {
                out[index] = self.node_prop_row(ids[index], ts, kid)?;
            }
        }
        Ok(true)
    }

    /// Whether the attached column source may answer every id at `ts` — the
    /// scan column's and the aggregate fold's whole-batch serving check
    /// (ADR-0734 point 6). `true` when no source is attached: there is
    /// nothing to gate.
    pub(crate) fn columnar_serves_batch(&self, ts: u64, ids: &[NodeId]) -> bool {
        self.column_source
            .get()
            .is_none_or(|source| source.serves_batch(ts, ids))
    }

    /// The columnar scan's chunk column for a batch (ADR-0734 point 3): `None`
    /// when no source is attached, it cannot answer the whole batch, or the
    /// batch holds an id changed since attach (point 6), so the scan builds
    /// the column from the compact records; a decode failure is the typed
    /// storage error it is, never a per-node default. The decode's cache
    /// growth is charged to the memory counter.
    pub(crate) fn columnar_scan_column(
        &self,
        key: &str,
        ids: &[NodeId],
        ts: u64,
    ) -> Result<Option<crate::exec::chunk::Column>> {
        let Some(source) = self.column_source.get() else {
            return Ok(None);
        };
        if !source.serves_batch(ts, ids) {
            return Ok(None);
        }
        self.with_column_source_charge(source, || source.chunk_column(ids, key))
    }

    /// The batch's row groups with the zones of `keys` over an attached column
    /// source (ADR-0734 point 4): `None` when no source is attached; else each
    /// touched group's positions in `ids` and one zone per key, read from the
    /// file's statistics — no column data is decoded. A group holding an id
    /// changed since attach (point 6), or every group of a read below the base
    /// snapshot, carries no zone: a stale statistic must never skip or fold it.
    pub(crate) fn columnar_zone_groups(
        &self,
        ids: &[NodeId],
        keys: &[&str],
        ts: u64,
    ) -> Result<Option<Vec<GroupZones>>> {
        let Some(source) = self.column_source.get() else {
            return Ok(None);
        };
        let mut groups =
            self.with_column_source_charge(source, || source.zone_groups(ids, keys))?;
        if !source.serves_batch(ts, ids) {
            for group in &mut groups {
                let bucket: Vec<NodeId> = group.indices.iter().map(|&index| ids[index]).collect();
                if !source.serves_batch(ts, &bucket) {
                    group.zones.fill(None);
                }
            }
        }
        Ok(Some(groups))
    }

    /// Run a read through the column source and charge whatever its decoded
    /// caches grew (or, on eviction, shrank) — the term `structure_bytes` folds
    /// in, so an incremental charge never drifts from the recount oracle.
    fn with_column_source_charge<R>(&self, source: &ColumnSource, run: impl FnOnce() -> R) -> R {
        let before = source.decoded_bytes();
        let result = run();
        let after = source.decoded_bytes();
        self.charge(after as i64 - before as i64);
        result
    }

    /// The loader's column-batch hook (ADR-0734 point 2): seal one
    /// parquet-wide node part's decoded Arrow batches into a row-group table
    /// and stage it. The batches arrive in file order — the loader decodes
    /// the part's row groups on the load pool and hands them over as it
    /// goes — so the part is never held whole beside the table; the
    /// conversion is `from_arrow_record_batch`, and the promoted columns
    /// never become `Node`/`PropertyMap` values here. The staged tables are
    /// sealed into the column source at `finish_restore`.
    pub(crate) fn stage_node_part(
        &self,
        batches: &mut dyn Iterator<Item = Result<RecordBatch>>,
    ) -> Result<()> {
        let Some(first) = batches.next() else {
            return Err(Error::storage(
                "the loader handed no column batches for a node part",
            ));
        };
        let first = first?;
        let schema = first.schema();
        #[cfg(feature = "test-hooks")]
        self.imported_column_batches
            .fetch_add(1, AtomicOrdering::Relaxed);
        #[cfg(feature = "test-hooks")]
        let mut counted = batches.inspect(|_| {
            self.imported_column_batches
                .fetch_add(1, AtomicOrdering::Relaxed);
        });
        #[cfg(feature = "test-hooks")]
        let rest: &mut dyn Iterator<Item = Result<RecordBatch>> = &mut counted;
        #[cfg(not(feature = "test-hooks"))]
        let rest = batches;
        let table = RowGroupTable::from_arrow_batches(
            schema.as_ref(),
            std::iter::once(Ok(first)).chain(rest),
            column_group_rows(),
        )?;
        self.column_parts.push(table);
        Ok(())
    }

    /// How many Arrow batches the loader's hook has received — the seam that
    /// proves the promoted columns reached the store as batches.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn imported_column_batches(&self) -> u64 {
        self.imported_column_batches.load(AtomicOrdering::Relaxed)
    }

    /// Seal the staged parts into the column source and attach it
    /// (ADR-0734 point 2): after the restore's last part, the tables become
    /// one source — first attach wins, and an empty staging attaches
    /// nothing (a store whose checkpoint carries no parquet-wide node part
    /// has no base tier).
    pub(crate) fn attach_pending_column_source(&self) {
        if self.column_parts.is_empty() {
            return;
        }
        let tables = self.column_parts.take();
        self.attach_column_source(Arc::new(ColumnSource::new(
            tables,
            COLUMN_DECODE_CACHE_BUDGET,
            self.commit_ts(),
        )));
    }

    /// The compact record's own property key names for `id` at `ts`, without
    /// the attached column source's promoted keys merged in — the store-on
    /// loader tests' proof that a parquet-wide part's promoted keys were left
    /// to the source (ADR-0734 point 8). `None` when no row is visible.
    #[doc(hidden)]
    pub fn compact_prop_keys(&self, id: NodeId, ts: u64) -> Option<Vec<String>> {
        let vers = self.nodes.get(&id)?;
        let ver = visible_version(&vers, ts)?;
        Some(ver.live.props.keys_as_strings(&self.interner))
    }

    /// How many parts the attached column source holds — the loader tests'
    /// seam and a store-info reader; zero when none is attached.
    #[doc(hidden)]
    pub fn column_source_parts(&self) -> usize {
        self.column_source.get().map_or(0, |source| source.parts())
    }

    /// Whether every part of the attached cell source carries every one of
    /// `keys` as a promoted column — the aggregate fold's "uniformly
    /// promoted across the covered parts" test (ADR-0734 point 3): a key
    /// residual in one part declines the decoded path, so the fold answers
    /// what the compact records hold rather than a partial column. `false`
    /// when no source is attached.
    pub(crate) fn columnar_uniform_keys(&self, keys: &[&str]) -> bool {
        let Some(source) = self.column_source.get() else {
            return false;
        };
        (0..source.parts()).all(|part| keys.iter().all(|key| source.carries(part, key).is_some()))
    }

    /// Whether a column source is attached — the parquet-wide store's one
    /// store tier. When one is, its restart installs no graph-built store:
    /// the source is the store.
    #[doc(hidden)]
    pub fn has_column_source(&self) -> bool {
        self.column_source.get().is_some()
    }

    /// Whether the attached column source carries `key` — the keys a
    /// store-on restore leaves out of the compact records (ADR-0734 point
    /// 8), so a read of the raw live record cannot answer them.
    pub(crate) fn promotes_property(&self, key: &str) -> bool {
        self.column_source
            .get()
            .is_some_and(|source| source.holds_key(key))
    }

    /// Stream the attached source's row groups, each group's promoted
    /// columns decoded for it (ADR-0734 point 8's builder view). `false`
    /// without a source or on a decode failure — a builder then answers from
    /// the compact records alone.
    pub(crate) fn stream_source_rows(&self, visit: &mut impl FnMut(&StreamedGroup<'_>)) -> bool {
        let Some(source) = self.column_source.get() else {
            return false;
        };
        source.stream_rows(visit).is_ok()
    }

    /// Whether the attached source holds `id`'s row and still serves it at
    /// `ts` — the covered row a streamed builder skips in its compact
    /// fallback.
    pub(crate) fn source_covers_node(&self, ts: u64, id: NodeId) -> bool {
        self.column_source
            .get()
            .is_some_and(|source| source.covers(ts, id))
    }

    /// The attached source's promoted keys per part, as interned ids — the
    /// keys a streamed row group answers, so a builder skips their compact
    /// copies and never observes one value twice.
    pub(crate) fn source_promoted_keys(&self) -> Vec<std::collections::HashSet<u32>> {
        let Some(source) = self.column_source.get() else {
            return Vec::new();
        };
        (0..source.parts())
            .map(|part| {
                source
                    .part_columns(part)
                    .into_iter()
                    .filter_map(|(name, _)| self.interner.get_id(&name))
                    .collect()
            })
            .collect()
    }

    /// The part holding `id`'s row group, when the source holds the id.
    pub(crate) fn source_part_of(&self, id: NodeId) -> Option<usize> {
        self.column_source
            .get()
            .and_then(|source| source.part_of(id))
    }

    /// A restored value for one property key, read through the attached
    /// column source and charged to the memory counter. `Ok(None)` when the
    /// key is not promoted, no source is attached, or the source holds no
    /// value for `id`; a decode failure is the typed storage error it is
    /// (ADR-0734 point 8) — after the drop there is no compact record left
    /// to answer the key, so a decode failure silently answered absent is a
    /// lost value.
    fn promoted_point(&self, id: NodeId, key: &str) -> Result<Option<Value>> {
        let Some(source) = self.column_source.get() else {
            return Ok(None);
        };
        if !source.holds_key(key) {
            return Ok(None);
        }
        let mut out = [None];
        self.with_column_source_charge(source, || source.read_into(&[id], key, &mut out))?;
        Ok(out[0].clone())
    }

    /// [`Self::promoted_point`] for one restored version: a version born at
    /// [`RESTORED_XMIN`](crate::graph::restore::RESTORED_XMIN) holds its
    /// promoted properties only in the column source; a version any write
    /// created carries its full row in the compact records, a delete
    /// included, so it never reads the source (a deleted promoted key must
    /// not resurrect).
    pub(crate) fn promoted_restored_value(
        &self,
        id: NodeId,
        kid: u32,
        xmin: u64,
    ) -> Result<Option<Value>> {
        if xmin != super::restore::RESTORED_XMIN {
            return Ok(None);
        }
        self.promoted_point(id, &self.interner.get(kid))
    }

    /// Merge the source's promoted keys into a materialized node read of a
    /// restored version — the `to_node` / export / checkpoint-writer path.
    /// A key the compact record already carries keeps its value: the record
    /// is the written row's authority, the source fills what it left out
    /// ([`Self::promoted_value`]).
    pub(crate) fn merge_promoted_node(
        &self,
        id: NodeId,
        xmin: u64,
        mut node: relate_core::Node,
    ) -> relate_core::Node {
        if xmin != super::restore::RESTORED_XMIN {
            return node;
        }
        for key in self.promoted_keys() {
            if node.properties.contains_key(key) {
                continue;
            }
            if let Some(value) = self.promoted_value(id, key) {
                std::sync::Arc::make_mut(&mut node.properties).insert(key.to_string(), value);
            }
        }
        node
    }

    /// Push every promoted key the source holds a value for onto a restored
    /// row's key set — the `keys(n)` / property-iteration path. A key the
    /// key set already lists is skipped without a source read.
    pub(crate) fn push_promoted_keys(
        &self,
        id: NodeId,
        xmin: u64,
        mut keys: Vec<String>,
    ) -> Vec<String> {
        if xmin != super::restore::RESTORED_XMIN {
            return keys;
        }
        for key in self.promoted_keys() {
            if keys.iter().any(|present| present == &**key) {
                continue;
            }
            if self.promoted_value(id, key).is_some() {
                keys.push(key.to_string());
            }
        }
        keys
    }

    /// Merge the source's promoted keys into a copy-on-write live record
    /// (ADR-0734 point 6): a write copies the node's full row into the live
    /// tier, so the written record shadows the base row for every key — a
    /// later `SET n.key = null` must remove the value, not leave the
    /// loader-dropped absence for the source to fill again.
    pub(crate) fn merge_promoted_live(
        &self,
        id: NodeId,
        mut live: crate::store::LiveNode,
    ) -> crate::store::LiveNode {
        for key in self.promoted_keys() {
            // Attach interns every promoted key name, so a source key
            // always has its id.
            let kid = self
                .interner
                .get_id(key)
                .expect("attach interns every column source key");
            if live.props.get(kid).is_some() {
                continue;
            }
            if let Some(value) = self.promoted_value(id, key) {
                live.props.set(kid, value);
            }
        }
        live
    }

    /// The materialization-side promoted read. A whole-node read
    /// (`to_node` / export / the checkpoint writer) answers from the compact
    /// record and this merge; a decode failure answers the key absent rather
    /// than aborting the whole-node read, because the query *value* reads
    /// (`node_prop_at`, the batched read) are the paths ADR-0734 point 8
    /// requires to surface the typed storage error.
    fn promoted_value(&self, id: NodeId, key: &str) -> Option<Value> {
        self.promoted_point(id, key).ok().flatten()
    }

    /// Fold the committed delta rows into rewritten base chunks at the
    /// checkpoint's cut `ts` and drop their delta entries (ADR-0734 point
    /// 6): every part holding a changed row is rebuilt from its own groups
    /// with the row's committed promoted cells patched in, swapped in as one
    /// part, and the row's entry dropped from the serving gate. A row is
    /// folded only when its committed state at `ts` is the whole story —
    /// exactly one version, born at or before `ts`; a row a snapshot pin
    /// keeps an older version of, or one a commit wrote after the cut, stays
    /// in the delta and answers from the compact or live tier.
    ///
    /// Rows no part holds (created since the restore) have no base chunk to
    /// fold into; their entries are dropped all the same, because the live
    /// tier holds the row and the checkpoint file carries it to the next
    /// open. The one entry point the checkpoint calls after its dump and
    /// version GC; a row the seal cannot fold is retried at the next
    /// checkpoint.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn seal_column_delta(&self, ts: u64) -> Result<()> {
        let Some(source) = self.column_source.get().cloned() else {
            return Ok(());
        };
        let delta = source.delta();
        if delta.is_empty() {
            return Ok(());
        }
        let mut sealable: BTreeMap<usize, Vec<(NodeId, u64)>> = BTreeMap::new();
        let mut unplaced: Vec<(NodeId, u64)> = Vec::new();
        for (id, stamp) in delta {
            if self.seal_ready(id, ts).is_none() {
                continue;
            }
            match source.part_of(id) {
                Some(part) => sealable.entry(part).or_default().push((id, stamp)),
                None => unplaced.push((id, stamp)),
            }
        }
        source.clear_delta(&unplaced);
        for (sealed_parts, (part, entries)) in sealable.into_iter().enumerate() {
            if seal_fault_after().is_some_and(|after| sealed_parts == after) {
                return Err(Error::storage(
                    "vortex store: the seal fault hook refused this part",
                ));
            }
            let ids: Vec<NodeId> = entries.iter().map(|(id, _)| *id).collect();
            let patches = self.seal_patches(&source, part, &ids);
            let before = source.structure_bytes();
            source.seal_part(part, &patches)?;
            self.charge(source.structure_bytes() as i64 - before as i64);
            source.clear_delta(&entries);
        }
        Ok(())
    }

    /// The delta's resident bytes — the changed-id entries a seal keeps
    /// bounded (ADR-0734 point 6). Zero when no source is attached.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn column_source_delta_bytes(&self) -> u64 {
        self.column_source
            .get()
            .map_or(0, |source| source.delta_bytes())
    }

    /// The delta's entry count — the seam a sustained-write test asserts.
    #[cfg(feature = "vortex-store")]
    #[doc(hidden)]
    pub fn column_source_delta_rows(&self) -> usize {
        self.column_source
            .get()
            .map_or(0, |source| source.delta_rows())
    }

    /// Whether a delta row's committed state at `ts` is the whole story —
    /// exactly one version, born at or before `ts`. A row with a retained
    /// older version (a pinned reader) or a write newer than the cut keeps
    /// its delta entry.
    fn seal_ready(&self, id: NodeId, ts: u64) -> Option<SealRow> {
        let Some(chain) = self.nodes.get(&id) else {
            // GC collected the row entirely: the base must drop it.
            return Some(SealRow::Deleted);
        };
        let mut versions = chain.iter();
        let first = versions.next()?;
        if versions.next().is_some() || first.xmin > ts {
            return None;
        }
        if first.xmax == 0 {
            return Some(SealRow::Live);
        }
        (first.xmax <= ts).then_some(SealRow::Deleted)
    }

    /// One part's rewrite patches: each id's committed promoted cells in the
    /// part's column order, or `None` for a row gone at the cut.
    fn seal_patches(
        &self,
        source: &ColumnSource,
        part: usize,
        ids: &[NodeId],
    ) -> HashMap<NodeId, RowPatch> {
        let kids: Vec<Option<u32>> = source
            .part_columns(part)
            .iter()
            .map(|(name, _)| self.interner.get_id(name))
            .collect();
        let mut patches = HashMap::with_capacity(ids.len());
        for &id in ids {
            let live = self
                .nodes
                .get(&id)
                .as_ref()
                .and_then(|chain| live_version(chain))
                .map(|ver| {
                    kids.iter()
                        .map(|kid| kid.and_then(|kid| ver.live.prop_by_id(kid)))
                        .collect()
                });
            patches.insert(id, live);
        }
        patches
    }

    /// One attached group's decoded column values (`Value::Null` for an
    /// absent cell), or `None` when no source is attached or the part does
    /// not carry the key — the loader tests' read of the sealed table.
    #[doc(hidden)]
    pub fn column_source_group_values(
        &self,
        part: usize,
        key: &str,
        group: usize,
    ) -> Result<Option<Vec<Value>>> {
        let Some(source) = self.column_source.get() else {
            return Ok(None);
        };
        let Some(column) = source.column(part, key, group)? else {
            return Ok(None);
        };
        Ok(Some(
            (0..column.len()).map(|row| column.value_at(row)).collect(),
        ))
    }
}

/// One delta row's committed state as the seal sees it at the cut: live
/// (fold its committed cells into the base) or deleted (drop its base row).
#[derive(Clone, Copy)]
enum SealRow {
    Live,
    Deleted,
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// How many parts a seal rewrites before it refuses — the fault
    /// injection the crash and mid-seal tests set (`None` = never).
    static SEAL_FAULT_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-hooks"))]
fn seal_fault_after() -> Option<usize> {
    SEAL_FAULT_AFTER.with(std::cell::Cell::get)
}

/// A production build injects no seal fault.
#[cfg(not(any(test, feature = "test-hooks")))]
fn seal_fault_after() -> Option<usize> {
    None
}

/// Run `f` with the seal refusing after it rewrote `parts` parts — the
/// fault injection of the crash-consistency tests (`test-hooks` for a
/// dependent crate's tests; `cfg(test)` items do not exist across a crate
/// boundary).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn with_seal_fault_after<T>(parts: usize, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SEAL_FAULT_AFTER.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(SEAL_FAULT_AFTER.with(|cell| cell.replace(Some(parts))));
    f()
}

fn vortex_error(error: impl std::fmt::Display) -> Error {
    Error::storage(format!("vortex store: {error}"))
}

#[cfg(test)]
mod account_tests;
#[cfg(test)]
mod drop_compact_tests;
#[cfg(test)]
mod reader_tests;
#[cfg(test)]
mod readers_tests;
#[cfg(test)]
mod seal_tests;
#[cfg(test)]
mod test_table;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;
