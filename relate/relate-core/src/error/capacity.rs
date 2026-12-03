//! The capacity-refusal vocabulary [`Error::Capacity`](super::Error::Capacity)
//! renders through: which contract was crossed ([`CapacityKind`]), the one
//! rendering per contract ([`capacity_detail`]), and the shared byte
//! formatter both employ (stellar F-5-1: kept out of `error.rs` so the enum,
//! its five message bodies, and their one shared helper don't compete with
//! that file's `Error` variants and constructors for headroom).

/// Which capacity contract a [`Error::Capacity`](super::Error::Capacity)
/// refusal belongs to (ADR-0042/ADR-0307 vs ADR-0463 vs ADR-0494). Public so
/// a consumer can render the class without parsing the message; the Display
/// already differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacityKind {
    /// The live graph + index cap (`--logical-graph-size-limit`, ADR-0042).
    Graph,
    /// One expression-built allocation over the per-value cap (ADR-0463).
    Expression,
    /// The per-record WAL payload cap (ADR-0650, ADR-0494): one commit
    /// record whose serialized payload crosses the store's resolved cap
    /// (`OpenOptions::wal_payload_limit`, defaulting to
    /// [`Error::WAL_PAYLOAD_CAP_BYTES`](super::Error::WAL_PAYLOAD_CAP_BYTES)),
    /// refused mid-serialization before any frame is written. `used` is the
    /// counted byte total at which the bounded serializer stopped — a lower
    /// bound of the record the statement tried to commit, never its final
    /// size.
    WalPayload,
    /// A shortest-path endpoint pattern matched more nodes than the route
    /// will list to pick its search side (ADR-0556, ADR-0567). `used` is
    /// the match count at which the bounded scan stopped — a lower bound,
    /// never the full match count — and `limit` the cap it consulted.
    SeekCandidates,
    /// The sealed adjacency tier's per-node type cap (ADR-0599): one node
    /// holds at most `u16::MAX` distinct relationship types in one
    /// direction — the span-length field's structural bound, refused at
    /// admission before the redo is logged. `used` is the distinct-type
    /// count the node would reach, `limit` the bound.
    AdjacencyTypes,
    /// The sealed adjacency tier's stream cap (ADR-0599): one direction's
    /// arena holds at most `u32::MAX` bytes of encoded hop streams — the
    /// entry-offset field's structural bound, refused at admission.
    /// `used` is the arena-plus-live-charge bound at which the batch was
    /// refused, `limit` the bound.
    SealedArena,
    /// The plan-wire budget (ADR-0628, the rust round's refinement): an
    /// EXPLAIN/PROFILE plan tree nested past
    /// [`crate::MAX_PLAN_WIRE_DEPTH`](crate::convert::MAX_PLAN_WIRE_DEPTH)
    /// container levels, refused at the plan-wire crossing before any
    /// consumer walk recurses. `used` is the level the crossing stopped at
    /// — a lower bound of the plan's true depth — and `limit` the budget.
    PlanWire,
}

/// The one rendering of the three capacity contracts: the graph line is
/// the historical byte contract (ADR-0042/ADR-0307, byte-identical); the
/// expression and WAL payload lines are the plain-language user messages
/// naming what hit the limit, the bound, and the one action.
pub(super) fn capacity_detail(kind: CapacityKind, used: u64, limit: u64) -> String {
    match kind {
        CapacityKind::Graph => format!("capacity exceeded: used={used} limit={limit}"),
        CapacityKind::Expression => format!(
            "This statement tried to build a single value of {}. This is a \
             safety limit protecting against memory exhaustion (not a \
             database limit) — build the value in smaller pieces, or raise \
             it with --expression-memory-limit.",
            human_bytes(used)
        ),
        // The cap is named in the binary unit ADR-0650 states it in, as
        // rendered from the `limit` the check consulted (the resolved cap,
        // not a re-spelled constant), so the message and the spec agree;
        // the remedy names the batching forms that stay under it.
        CapacityKind::WalPayload => format!(
            "This statement tried to commit a single WAL record of at \
             least {}. This is a safety limit protecting against memory \
             exhaustion — the per-commit WAL payload cap is {} (ADR-0650); \
             commit the data in smaller transactions (CALL {{ … }} IN \
             TRANSACTIONS OF n ROWS, or client-side batches).",
            human_bytes(used),
            human_bytes(limit)
        ),
        CapacityKind::SeekCandidates => format!(
            "A shortest-path endpoint pattern matches at least {used} nodes; \
             the search lists at most {limit} to choose its side. This is a \
             safety limit protecting against memory exhaustion — bind the \
             endpoint or narrow it with an indexed property."
        ),
        CapacityKind::AdjacencyTypes => format!(
            "One node would hold {used} distinct relationship types in a \
             single direction; the in-memory adjacency arena addresses at \
             most {limit}. This is a structural bound of the store, not a \
             tunable limit — reduce the distinct relationship types on the \
             node."
        ),
        CapacityKind::SealedArena => format!(
            "One direction's in-memory adjacency arena holds at most {} of \
             encoded relationship streams; this write would take it to {}. \
             This embedded store is not built for that scale — keep the \
             graph's adjacency under the bound.",
            human_bytes(limit),
            human_bytes(used)
        ),
        CapacityKind::PlanWire => format!(
            "This statement's query plan nests at least {used} container \
             levels; the plan-wire budget is {limit}. This is a safety limit \
             protecting against stack exhaustion — the statement itself \
             executed; only its plan document is refused. Split the \
             statement into shorter clause chains to see the plan."
        ),
    }
}

/// A user-facing byte size: MB/GB at whole units, never the raw byte count.
fn human_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:.0} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.0} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.0} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} bytes")
    }
}
