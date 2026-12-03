//! The property-store seam at the executor's read boundary (ADR-0665): the
//! live point reads a property representation answers for the executor. The
//! default implementation is the in-memory store's compact live records
//! (ADR-0033); a columnar store implements the same trait, and the engine
//! adapter maps interned key ids at the boundary (ADR-0541).
//!
//! [`Graph::node_prop_id_at`](super::Graph::node_prop_id_at) reads through
//! [`PropStore::point`], so every point read has one implementation. The
//! set and aggregate shapes do not route here (ADR-0734 point 3): equality
//! seeks run through the lazy postings and the aggregate ladder through the
//! postings walk and the scan.

use std::sync::{Arc, OnceLock};

use relate_core::{NodeId, Result, Value};

use super::*;

/// One aggregate a fold read asks of one column — the aggregate ladder's
/// `min`/`max`/`count` asks spelled once (the extremum direction is
/// `Extremum`'s, not a second vocabulary).
#[derive(Clone, Copy)]
pub enum PropFold {
    Count,
    Min,
    Max,
}

/// The property-read contract the executor's read boundary dispatches to.
pub trait PropStore: Send + Sync + std::fmt::Debug {
    /// Point read: the value of `kid` on `id`, visible at `ts`. `Ok(None)`
    /// is a miss, not a final answer: the compact records answer every
    /// store miss (the store is additive — its worst case is the default
    /// engine's every case). A decode failure is the typed storage error
    /// it is (ADR-0734 point 8).
    fn point(&self, ts: u64, id: NodeId, kid: u32) -> Result<Option<Value>>;

    /// Batched point read: the values of `kid` on `ids`, visible at `ts`,
    /// written position-wise into `out`.
    ///
    /// The default implementation loops [`Self::point`] into `out`.
    fn point_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for point_batch"
        );
        for (i, &id) in ids.iter().enumerate() {
            out[i] = self.point(ts, id, kid)?;
        }
        Ok(())
    }

    /// Whether the store carries a column for interned key `kid`. A store
    /// that promotes only some types answers the keys it carries. Required,
    /// with no permissive default: a store that forgot to declare it would
    /// answer `point` for a key it has no column for, reporting null where
    /// the compact records hold the value.
    fn carries(&self, kid: u32) -> bool;

    /// Whether the store answers reads at `ts`; a store built from one
    /// snapshot declines every other timestamp, and the compact records
    /// answer. Required for the same reason as [`Self::carries`].
    fn serves_at(&self, ts: u64) -> bool;

    /// The publication feed (ADR-0665's versioning step 1): every row a
    /// commit changed arrives here once, inside the publication's write
    /// window and BEFORE the commit's ts becomes visible to readers
    /// (`end_write` feeds the store, then stores `published_ts`) — a
    /// reader that resolves the new ts must find the delta already
    /// holding the publication, never the pre-commit columns. A store that keeps a delta overlay appends these as its
    /// versioned entries; one that serves a single immutable snapshot
    /// (the round-1/3 shape) can decline future reads instead, with an
    /// empty arm stating that choice. Required, with no permissive
    /// default, for the same reason as [`Self::carries`]: a store that
    /// forgot to declare its feed policy would silently drop every
    /// publication. `ts` is monotonic across calls; an aborted write
    /// never reaches here.
    fn on_publication(&self, ts: u64, rows: &[PublishedRow]);
}

/// One changed row a publication hands the attached store — the
/// delta-overlay feed (ADR-0665's versioning step 1): the row's committed
/// state at the publication's `ts`. `props` is the row's FULL property
/// state by interned key (a key the store carries that is absent here is
/// absent at `ts` — the row state, not a patch); `labels` are the interned
/// label ids it carries; `deleted` is the tombstone for a row the commit
/// removed.
pub struct PublishedRow {
    pub id: NodeId,
    pub labels: Vec<u32>,
    pub props: Vec<(u32, Value)>,
    pub deleted: bool,
}

/// The seam's one point-read resolution, stated once beside the trait it
/// governs (ADR-0665 A/B): a store that carries `kid` answers first; a
/// miss — a key it does not carry, or the store's own `None` — falls to
/// the compact records. A store miss is not a final answer: the store is
/// additive, so the attached engine's worst case is the default engine's
/// every case (a broken column, a delta the base tier cannot see, or a
/// genuinely absent property all resolve through the fallback, one
/// version-chain probe). Both read boundaries — the graph's own `point`
/// and the statement-resolved overlay — resolve through this one shape,
/// so a miss can only ever mean the fallback.
impl Graph {
    pub(crate) fn point_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        id: NodeId,
        kid: u32,
    ) -> Result<Option<Value>> {
        if let Some(store) = store.filter(|store| store.carries(kid)) {
            if let Some(value) = store.point(ts, id, kid)? {
                return Ok(Some(value));
            }
        }
        self.node_prop_row(id, ts, kid)
    }

    pub(crate) fn point_batch_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        assert_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for point_batch_through"
        );
        if let Some(store) = store.filter(|store| store.carries(kid)) {
            store.point_batch(ts, ids, kid, out)?;
            for (i, &id) in ids.iter().enumerate() {
                if out[i].is_none() {
                    out[i] = self.node_prop_row(id, ts, kid)?;
                }
            }
        } else {
            for (i, &id) in ids.iter().enumerate() {
                out[i] = self.node_prop_row(id, ts, kid)?;
            }
        }
        Ok(())
    }
}

/// The default store: the compact live records in the MVCC version chains.
impl PropStore for Graph {
    fn point(&self, ts: u64, id: NodeId, kid: u32) -> Result<Option<Value>> {
        self.point_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            id,
            kid,
        )
    }

    fn point_batch(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: u32,
        out: &mut [Option<Value>],
    ) -> Result<()> {
        self.point_batch_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            ids,
            kid,
            out,
        )
    }

    // The compact records carry every interned key and answer every
    // timestamp (visibility is resolved in `point`).
    fn carries(&self, _kid: u32) -> bool {
        true
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    // The compact records ARE the live store: a publication changes them
    // directly, so there is nothing to feed a second representation.
    fn on_publication(&self, _ts: u64, _rows: &[PublishedRow]) {}
}

/// The attached experimental store's whole state (ADR-0665 A/B) — the
/// shared cell, the publication feed's pending rows, and the
/// write-lifecycle hooks that keep them — one bundle beside its contract
/// in this module, so the graph's central state file carries one field.
#[derive(Debug, Default)]
pub(crate) struct AttachedStore {
    /// The installed store; empty until [`Self::attach`] publishes one.
    cell: OnceLock<Arc<dyn PropStore>>,
    /// Rows a write window marked for the attached tiers' publication feed
    /// (ADR-0665 versioning step 1, ADR-0734 point 6) — taken and handed to
    /// the store's delta overlay and the column source's serving gate at the
    /// commit's publication close, cleared on abort. Beside the checkpoint's
    /// own dirty sets, not part of them: the checkpoint's take-and-clear must
    /// never starve the feed.
    pending: std::sync::Mutex<std::collections::HashSet<NodeId>>,
}

impl AttachedStore {
    /// Install a store: first attach wins, a second call leaves the
    /// published store untouched, drops the argument, and returns
    /// `false`. The graph must be quiescent — the store is built from
    /// its state at attach time.
    pub(crate) fn attach(&self, store: Arc<dyn PropStore>) -> bool {
        self.cell.set(store).is_ok()
    }

    /// The installed store, if any.
    pub(crate) fn get(&self) -> Option<&Arc<dyn PropStore>> {
        self.cell.get()
    }

    /// Mark `id` for the publication feed. The caller decides whether any
    /// attached tier consumes it, so the default write path pays no second
    /// mutex for a set nobody drains.
    pub(crate) fn mark_pending(&self, id: NodeId) {
        self.pending.lock().unwrap().insert(id);
    }

    /// The write window's marked rows, taken: the commit's publication
    /// close materializes and hands them to the store.
    pub(crate) fn take_pending(&self) -> Vec<NodeId> {
        std::mem::take(&mut *self.pending.lock().unwrap())
            .into_iter()
            .collect()
    }

    /// An aborted write never reaches the feed.
    pub(crate) fn clear(&self) {
        self.pending.lock().unwrap().clear();
    }
}

impl Graph {
    /// Install an experimental property store (ADR-0665 A/B): point reads
    /// then route to it.
    #[doc(hidden)]
    pub fn attach_prop_store(&self, store: Arc<dyn PropStore>) -> bool {
        self.attached_store.attach(store)
    }

    /// The interned id of `name`, if a property or label of that name has
    /// been interned. The A/B harnesses map their name-keyed lookups through
    /// this boundary.
    #[doc(hidden)]
    pub fn interned_id(&self, name: &str) -> Option<u32> {
        self.interner.get_id(name)
    }

    /// Whether a store is attached — the CLI's experimental store-info note
    /// reads this without reaching the store.
    #[doc(hidden)]
    pub fn has_attached_prop_store(&self) -> bool {
        self.attached_prop_store().is_some()
    }

    /// The store attached to this graph, if any.
    pub(crate) fn attached_prop_store(&self) -> Option<&Arc<dyn PropStore>> {
        self.attached_store.get()
    }

    /// The attached store when it answers reads at `ts` — the one
    /// attached-store gate every read shape consults.
    fn serving_store(&self, ts: u64) -> Option<&Arc<dyn PropStore>> {
        self.attached_prop_store()
            .filter(|store| store.serves_at(ts))
    }

    /// [`Self::serving_store`] as an owned handle — the per-statement
    /// resolution's one-time call (ADR-0665 A/B): a statement's read guard
    /// pins the publication epoch, so this answer cannot move while the
    /// statement runs (ADR-0508's placement argument), and every read
    /// below the overlay dispatches through the one handle instead of
    /// re-resolving per read.
    pub(crate) fn serving_store_handle(&self, ts: u64) -> Option<Arc<dyn PropStore>> {
        self.serving_store(ts).cloned()
    }

    /// The compact records' own point read — the default arm of
    /// [`PropStore::point`] and the per-statement resolution's fallback
    /// when the resolved store declines a key. A restored version whose
    /// record no longer holds a promoted key reads it from the column
    /// source (ADR-0734 point 8).
    pub(crate) fn node_prop_row(&self, id: NodeId, ts: u64, kid: u32) -> Result<Option<Value>> {
        let Some(vers) = self.nodes.get(&id) else {
            return Ok(None);
        };
        let Some(ver) = visible_version(&vers, ts) else {
            return Ok(None);
        };
        self.prop_for_version(id, &ver, kid)
    }

    /// One visible version's value for `kid`, serving a promoted key from
    /// the column source when a restored version's compact record no longer
    /// holds it (ADR-0734 point 8). A version any write created carries its
    /// full row — a promoted-key delete included — so the source is never
    /// consulted for it; only a version born at
    /// [`RESTORED_XMIN`](super::restore::RESTORED_XMIN) reads the source.
    /// The `nodes` guard stays alive across the source read: the source is
    /// its own lock, never this map's.
    pub(in crate::graph) fn prop_for_version(
        &self,
        id: NodeId,
        ver: &super::chain::VerRef<'_, crate::store::LiveNode>,
        kid: u32,
    ) -> Result<Option<Value>> {
        if let Some(value) = ver.live.prop_by_id(kid) {
            return Ok(Some(value));
        }
        self.promoted_restored_value(id, kid, ver.xmin)
    }

    /// Hand every attached tier the rows this commit changed — the
    /// delta-overlay feed (ADR-0665's versioning step 1) and the column
    /// source's serving gate (ADR-0734 point 6). Runs inside the publication
    /// close, after the commit's versions are visible in the compact records
    /// and before the commit timestamp becomes visible to readers. The
    /// column source receives the changed ids themselves; the store receives
    /// each pending row's committed state, materialized once (labels by id,
    /// properties by id from the compact record), the tombstone for a row the
    /// commit removed. Aborted writes never reach here — `abort_write` clears
    /// the pending set without publishing.
    pub(in crate::graph) fn publish_commit(&self, ts: u64) {
        let ids = self.attached_store.take_pending();
        if ids.is_empty() {
            // The pending set drained above, so a later attach never
            // receives a stale backlog.
            return;
        }
        #[cfg(feature = "vortex-store")]
        if let Some(source) = self.column_source.get() {
            source.commit_dirty(ts, &ids);
        }
        let Some(store) = self.attached_prop_store() else {
            return;
        };
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            let vers = self.nodes.get(&id);
            match vers.as_ref().and_then(|vers| visible_version(vers, ts)) {
                Some(v) => rows.push(PublishedRow {
                    id,
                    labels: v.live.labels.clone(),
                    props: v
                        .live
                        .props
                        .iter()
                        .map(|(kid, value)| (kid, value.clone()))
                        .collect(),
                    deleted: false,
                }),
                None => rows.push(PublishedRow {
                    id,
                    labels: Vec::new(),
                    props: Vec::new(),
                    deleted: true,
                }),
            }
        }
        store.on_publication(ts, &rows);
    }
}
