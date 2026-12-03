//! The graph's read accessors: the version walk every `*_at` read takes,
//! the value materializers, the wholesale id enumerators, and the
//! source-scoped pull identity (ADR-0080).

use std::ops::ControlFlow;
use std::sync::Arc;

use relate_core::{NodeId, RelId, Value};

use crate::redo::PullKind;

use super::chain::{Chain, VerRef};
use super::id_vec::IdVec;
use super::Graph;

/// Default node chunk size for streaming `IdVec` scans.
#[allow(dead_code)]
pub(crate) const DEFAULT_SCAN_CHUNK: usize = 1024;

/// A dense index subrange (plus optional overflow side-map) for partitioned
/// streaming node scans over [`Graph`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeScanRange {
    pub start: usize,
    pub end: usize,
    pub include_overflow: bool,
}

/// The visible version at `ts` — the one walk every `*_at` read takes
/// over a version chain (LABS-337's extraction of the previously
/// five-times-spelled rev-find).
pub(super) fn visible_version<Live>(vers: &Chain<Live>, ts: u64) -> Option<VerRef<'_, Live>> {
    vers.visible_at(ts)
}

/// The LIVE version — the last `xmax == 0` one, not a ts-probe: the
/// maintained-statistics paths run inside the write window, where a rel
/// created earlier in the same batch is invisible at `commit_ts` and one
/// deleted in the batch keeps a live-looking pre-delete version. The
/// `xmax == 0` convention is the one every live-version reader in the graph
/// module uses (`live_label_ids`, the rebuild's live-rel scan, and the
/// constraint_keys family's snapshots and backfills).
pub(super) fn live_version<Live>(vers: &Chain<Live>) -> Option<VerRef<'_, Live>> {
    vers.live()
}

/// The ids of `map` visible at `ts`, ascending — the one collector behind
/// the wholesale node and relationship enumerators.
fn visible_ids<Live>(map: &IdVec<Chain<Live>>, ts: u64) -> Vec<i64> {
    let mut ids = Vec::new();
    map.for_each(|id, vers| {
        if visible_version(vers, ts).is_some() {
            ids.push(id);
        }
    });
    ids.sort();
    ids
}

impl Graph {
    pub fn node_value(&self, id: NodeId) -> Value {
        self.node(id).map(Value::from_node).unwrap_or(Value::Null)
    }

    pub fn rel_value(&self, id: RelId) -> Value {
        self.rel(id)
            .map(Value::from_relationship)
            .unwrap_or(Value::Null)
    }

    pub fn pull_identity_get(&self, source: &str, kind: PullKind, remote_id: &str) -> Option<i64> {
        self.pull_identity.get(source, kind, remote_id)
    }

    pub fn pull_identity_put(
        &self,
        source: String,
        kind: PullKind,
        remote_id: String,
        local_id: i64,
    ) {
        self.pull_identity.put(source, kind, remote_id, local_id);
    }

    pub fn drop_pull_identity(&self, kind: PullKind, local_id: i64) {
        self.pull_identity.remove(kind, local_id);
    }

    pub fn all_rel_ids(&self) -> Vec<RelId> {
        self.all_rel_ids_at(self.read_ts())
    }

    pub fn all_rel_ids_at(&self, ts: u64) -> Vec<RelId> {
        visible_ids(&self.rels, ts)
    }

    pub fn all_node_ids(&self) -> Vec<NodeId> {
        self.all_node_ids_at(self.read_ts())
    }

    pub fn all_node_ids_at(&self, ts: u64) -> Vec<NodeId> {
        visible_ids(&self.nodes, ts)
    }

    /// Dense slot span of the node store, holes included (overflow side-map
    /// entries are not counted in the span).
    pub(crate) fn node_scan_span(&self) -> usize {
        self.nodes.span()
    }

    /// Resolve an interned label id back to its shared string spelling.
    pub(crate) fn label_name(&self, lid: u32) -> Arc<str> {
        self.interner.get(lid)
    }

    /// Stream visible node ids in `range` at snapshot `ts` in bounded slices
    /// of at most `chunk_size` ids, optionally filtered to nodes carrying
    /// `label_id`. The `IdVec` read lock is acquired once per chunk and
    /// dropped before invoking `f`, so `f` may safely re-enter the store.
    pub(crate) fn for_each_node_chunk_in_range_at<E>(
        &self,
        range: NodeScanRange,
        ts: u64,
        chunk_size: usize,
        label_id: Option<u32>,
        mut f: impl FnMut(&[NodeId]) -> ControlFlow<Result<(), E>>,
    ) -> Result<(), E> {
        let step = chunk_size.max(1);
        let mut buf = Vec::with_capacity(step);
        let mut cursor = range.start;
        while cursor < range.end {
            self.nodes.fill_chunk_in_range(
                &mut cursor,
                range.end,
                step,
                |vers| {
                    visible_version(vers, ts)
                        .is_some_and(|v| label_id.is_none_or(|lid| v.live.has_label(lid)))
                },
                &mut buf,
            );
            if buf.is_empty() {
                break;
            }
            if let ControlFlow::Break(res) = f(&buf) {
                return res;
            }
        }
        if range.include_overflow {
            self.nodes.collect_overflow(
                |vers| {
                    visible_version(vers, ts)
                        .is_some_and(|v| label_id.is_none_or(|lid| v.live.has_label(lid)))
                },
                &mut buf,
            );
            for slice in buf.chunks(step) {
                if let ControlFlow::Break(res) = f(slice) {
                    return res;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::ops::ControlFlow;
    use std::sync::Arc;

    use relate_core::PropertyMap;

    use super::*;
    use crate::redo::RedoOp;

    fn create_node_op(id: NodeId, labels: &[&str]) -> RedoOp {
        RedoOp::CreateNode {
            id,
            labels: Arc::new(labels.iter().map(|l| (*l).to_string()).collect()),
            properties: Arc::new(PropertyMap::new()),
        }
    }

    fn collect_chunks(
        g: &Graph,
        range: NodeScanRange,
        chunk_size: usize,
        label_id: Option<u32>,
    ) -> (Vec<NodeId>, usize) {
        let mut out = Vec::new();
        let mut chunks = 0;
        let ts = g.read_ts();
        g.for_each_node_chunk_in_range_at::<()>(range, ts, chunk_size, label_id, |chunk| {
            chunks += 1;
            // Re-entrancy check: reading `g.node` inside the callback must not deadlock.
            for &id in chunk {
                assert!(g.node_at(id, ts).is_some());
            }
            out.extend_from_slice(chunk);
            ControlFlow::Continue(())
        })
        .unwrap();
        (out, chunks)
    }

    #[test]
    fn chunk_scan_matches_all_node_ids_across_boundaries_holes_and_overflow() {
        for count in [0usize, 1023, 1024, 1025] {
            let g = Graph::default();
            let ops: Vec<RedoOp> = (0..count)
                .map(|i| create_node_op(i as i64, if i % 3 == 0 { &["Tag"] } else { &["Other"] }))
                .collect();
            if !ops.is_empty() {
                g.apply_redo(ops, 1).unwrap();
            }
            // Delete every 5th node to leave tombstones/holes.
            let del_ops: Vec<RedoOp> = (0..count)
                .filter(|i| i % 5 == 0)
                .map(|i| RedoOp::DeleteNode { id: i as i64 })
                .collect();
            if !del_ops.is_empty() {
                g.apply_redo(del_ops, 2).unwrap();
            }
            // Insert an overflow side-map node via apply_redo so commit_ts advances.
            let overflow_id = 100_000_000i64;
            g.apply_redo(vec![create_node_op(overflow_id, &["Tag"])], 3)
                .unwrap();

            let full = NodeScanRange {
                start: 0,
                end: g.node_scan_span(),
                include_overflow: true,
            };
            let (got, _) = collect_chunks(&g, full, DEFAULT_SCAN_CHUNK, None);
            assert_eq!(got, g.all_node_ids(), "count={count}");

            if let Some(tag_lid) = g.label_id("Tag") {
                let (got_tag, _) = collect_chunks(&g, full, 128, Some(tag_lid));
                let mut expected_tag: Vec<NodeId> = (0..count)
                    .filter(|i| i % 3 == 0 && i % 5 != 0)
                    .map(|i| i as i64)
                    .collect();
                expected_tag.push(overflow_id);
                assert_eq!(got_tag, expected_tag, "label filter count={count}");
            }
        }
    }

    #[test]
    fn chunk_scan_stops_early_on_break() {
        let g = Graph::default();
        let ops: Vec<RedoOp> = (0..2500).map(|i| create_node_op(i, &[])).collect();
        g.apply_redo(ops, 1).unwrap();

        let full = NodeScanRange {
            start: 0,
            end: g.node_scan_span(),
            include_overflow: true,
        };
        let mut chunks_seen = 0usize;
        let mut ids_seen = 0usize;
        g.for_each_node_chunk_in_range_at::<()>(full, g.read_ts(), 512, None, |chunk| {
            chunks_seen += 1;
            ids_seen += chunk.len();
            ControlFlow::Break(Ok(()))
        })
        .unwrap();
        assert_eq!(chunks_seen, 1);
        assert_eq!(ids_seen, 512);
    }
}
