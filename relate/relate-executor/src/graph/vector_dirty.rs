//! The per-node write-tracking map shared by the vector caches (ADR-0705
//! matrix, ADR-0424 companion): which carriers were written since a cache last
//! reflected them, stamped with the writes' commit-timestamp [`DirtySpan`].
//! A cache refreshes only the dirty rows a reader's snapshot can see, and
//! serves a reader only when no such write is still unapplied.
//!
//! Lock order, for both vector caches: the cache's own lock, then (briefly)
//! this lock. The write hooks take only this lock, while a `nodes` guard may
//! be held, and no path holds it while it takes any other lock.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use relate_core::NodeId;

use super::dirty_span::DirtySpan;
use super::{CoreMap, Graph};

/// Carrier id → [`DirtySpan`] of writes that its cached vector row does not
/// reflect yet.
#[derive(Debug, Default)]
pub(super) struct DirtyWrites(Mutex<HashMap<NodeId, DirtySpan>>);

impl DirtyWrites {
    /// Whether a write the snapshot `ts` can see is still unapplied.
    pub(super) fn has_pending_at(&self, ts: u64) -> bool {
        self.0
            .lock()
            .expect("vector dirty lock poisoned")
            .values()
            .any(|span| span.has_pending_at(ts))
    }

    /// Remove and return the ids with a write `<= ts`; an id that also has
    /// a newer write stays, narrowed to start at `ts + 1`.
    pub(super) fn take_pending_at(&self, ts: u64) -> Vec<NodeId> {
        let mut dirty = self.0.lock().expect("vector dirty lock poisoned");
        let mut taken = Vec::new();
        dirty.retain(|&id, span| {
            if !span.has_pending_at(ts) {
                return true;
            }
            taken.push(id);
            match span.clear_up_to(ts) {
                Some(remaining) => {
                    *span = remaining;
                    true
                }
                None => false,
            }
        });
        taken
    }

    pub(super) fn note_write(&self, id: NodeId, ts: u64) {
        let mut dirty = self.0.lock().expect("vector dirty lock poisoned");
        dirty
            .entry(id)
            .and_modify(|span| span.note_write(ts))
            .or_insert_with(|| DirtySpan::single(ts));
    }
}

fn note_vector_map_write<S>(
    map: &CoreMap<(u32, u32), Arc<S>>,
    labels: &[u32],
    id: NodeId,
    ts: u64,
    note: impl Fn(&S, NodeId, u64),
) {
    for entry in map.iter() {
        if labels.contains(&entry.key().0) {
            note(entry.value(), id, ts);
        }
    }
}

impl Graph {
    /// Record a node write for every cached vector matrix and companion keyed
    /// on one of `labels`. Free when `labels` is empty or neither cache has
    /// any slot; evaluates `read_ts` at most once per write event.
    pub(super) fn vector_caches_note_write(
        &self,
        labels: &[u32],
        id: NodeId,
        read_ts: impl FnOnce() -> u64,
    ) {
        let caches = &self.indexes.caches;
        if labels.is_empty()
            || (caches.vector_matrices.is_empty() && caches.vector_companions.is_empty())
        {
            return;
        }
        let ts = read_ts();
        note_vector_map_write(
            &caches.vector_matrices,
            labels,
            id,
            ts,
            super::vector_matrix::VectorMatrixSlot::note_write,
        );
        note_vector_map_write(
            &caches.vector_companions,
            labels,
            id,
            ts,
            super::vector_companion::VectorCompanionSlot::note_write,
        );
    }
}
