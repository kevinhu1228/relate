//! The serve-or-rebuild policy the two vector caches share (ADR-0705 packed
//! matrix, ADR-0424 binary companion): what a reader at snapshot `ts` with a
//! `dim`-length query must do with a slot built at another snapshot or
//! dimension. One spelling for both caches, so a new decline or rebuild
//! reason lands here once instead of in two lockstep arms.

/// What a reader must do with a built slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotAccess {
    /// The slot was built past the reader's snapshot. Never rewind a valid
    /// cache for an older pinned reader; it takes the `Value` scan.
    Refuse,
    /// The slot serves another index (a drop and re-create on the pair
    /// changed the dimension) or has drifted: rebuild it for this reader.
    Rebuild,
    /// Bring the slot current at the reader's snapshot and serve it.
    Refresh,
}

/// The decision for a slot built at `built_ts` for `built_dim`, read by a
/// `dim`-length query at snapshot `ts`; `stale` is the slot's own drift mark
/// (always false for the matrix, which has no drift mark).
pub(super) fn slot_access(
    built_dim: usize,
    built_ts: u64,
    dim: usize,
    ts: u64,
    stale: bool,
) -> SlotAccess {
    if built_dim != dim {
        SlotAccess::Rebuild
    } else if built_ts > ts {
        SlotAccess::Refuse
    } else if stale {
        SlotAccess::Rebuild
    } else {
        SlotAccess::Refresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The three reasons and the serve arm, one assertion each: the arms are
    /// the policy both caches consult, so a reordering that lets a rebuild
    /// rewind a pinned reader reds here.
    #[test]
    fn the_decision_covers_dimension_snapshot_and_drift() {
        assert_eq!(slot_access(4, 10, 8, 10, false), SlotAccess::Rebuild);
        assert_eq!(slot_access(4, 10, 8, 20, false), SlotAccess::Rebuild);
        assert_eq!(slot_access(4, 10, 4, 5, false), SlotAccess::Refuse);
        assert_eq!(slot_access(4, 10, 4, 10, false), SlotAccess::Refresh);
        assert_eq!(slot_access(4, 10, 4, 10, true), SlotAccess::Rebuild);
        assert_eq!(slot_access(4, 10, 4, 5, true), SlotAccess::Refuse);
    }
}
