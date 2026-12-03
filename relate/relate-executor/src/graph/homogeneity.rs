//! Endpoint-label homogeneity and clean-adjacency proof helpers over
//! `Graph::count_stats` (ADR-0739).

use std::collections::HashMap;

use relate_ir::Direction;

use super::count_state::{CountDelta, RelCounts};
use super::Graph;

/// Proof from a consistency-windowed `CountStats` read that `O(1)` typed
/// adjacency lengths are exact and endpoint-label homogeneous for a directed
/// hop (ADR-0739).
#[derive(Clone, Copy, Debug)]
pub(crate) struct HomogeneityProof {
    /// Whether any type in the hop has at least one live self-loop.
    pub(crate) has_self_loops: bool,
    /// Monotonic `Graph::write_epoch` captured inside the consistency window;
    /// callers re-verify this after the `O(V)` degree loop so any concurrent
    /// write, commit, or abort causes a clean decline to the MVCC-versioned
    /// pipeline without ABA races.
    pub(crate) write_epoch: u64,
}

impl Graph {
    /// Record that `type_id`'s adjacency chunks may contain uncompacted
    /// tombstones or repositioned/reused hops until the next wholesale rebuild
    /// (ADR-0739).
    pub(super) fn mark_adj_type_dirty(&self, type_id: u32) {
        self.count_stats
            .lock()
            .unwrap()
            .rel
            .dirty_adj_types
            .insert(type_id);
    }

    /// Update one endpoint-side label count map for an incident relationship
    /// during a node label mutation (ADR-0739).
    pub(super) fn bump_side_label_counts(
        counts: &mut RelCounts,
        type_id: u32,
        is_out: bool,
        labels: &[u32],
        delta: CountDelta,
    ) {
        let side = if is_out {
            &mut counts.start_label_counts
        } else {
            &mut counts.end_label_counts
        };
        for &label in labels {
            let _ = Self::count_entry(side, &(type_id, label), delta, 0);
        }
    }

    /// Consistency-windowed check proving that `typed_adj_len` is exact and
    /// every reached endpoint of `type_ids` in `dir` carries all `req_labels`
    /// (ADR-0739). Returns `None` if `exact()` fails, any type has dirty
    /// adjacency, `dir` is `Both` with any live self-loop, or any type is
    /// non-homogeneous for any required label.
    pub(crate) fn windowed_homogeneity_proof(
        &self,
        exact: impl FnOnce() -> bool,
        dir: Direction,
        type_ids: &[u32],
        req_labels: &[u32],
    ) -> Option<HomogeneityProof> {
        self.windowed_read(exact, |stats| {
            let mut has_self_loops = false;
            for &tid in type_ids {
                if stats.rel.dirty_adj_types.contains(&tid) {
                    return None;
                }
                if stats.rel.self_loop_counts.get(&tid).copied().unwrap_or(0) > 0 {
                    if matches!(dir, Direction::Both) {
                        // `typed_adj_len_ids(..., Both, ...)` sums `out + in`,
                        // double-counting self-loops compared to openCypher's
                        // single undirected traversal of a self-loop.
                        return None;
                    }
                    has_self_loops = true;
                }
                let total = stats.rel.rel_type_counts.get(&tid).copied().unwrap_or(0);
                if total > 0 && !req_labels.is_empty() {
                    for &lid in req_labels {
                        let side_ok = |counts: &HashMap<(u32, u32), u64>| {
                            counts.get(&(tid, lid)).copied().unwrap_or(0) == total
                        };
                        let ok = match dir {
                            Direction::Outgoing => side_ok(&stats.rel.end_label_counts),
                            Direction::Incoming => side_ok(&stats.rel.start_label_counts),
                            Direction::Both => {
                                side_ok(&stats.rel.end_label_counts)
                                    && side_ok(&stats.rel.start_label_counts)
                            }
                        };
                        if !ok {
                            return None;
                        }
                    }
                }
            }
            Some(HomogeneityProof {
                has_self_loops,
                write_epoch: self.write_epoch_snapshot(),
            })
        })
    }
}
