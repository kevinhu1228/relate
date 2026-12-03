//! The committed schema's open-tail application (ADR-0649): what a
//! file-based store's format defines as engine-read, user-owned,
//! version-controlled schema — extracted and validated by the
//! codec's load, carried by [`CommittedSchema`] — becomes the
//! store's runtime state here, never inside the load. Two reasons
//! the tail is the only right place:
//!
//! - The schema text mirror's open-time verification (ADR-0481 §4)
//!   compares the **checkpointed** state; a committed change applied
//!   inside the load would read as drift and refuse the first open
//!   after any file edit — the exact pull-then-open flow the file
//!   exists for. The tail runs after the verification.
//! - The application is the replay path's own machinery: the catalog
//!   facts go in as the redo ops DDL commits record
//!   (`CreateIndex` + `CatalogIndexDetail`, `SetCurrentGraphType`),
//!   through `Graph::apply_redo` — every invariant the redo
//!   applier enforces (group validation, the theater's derived
//!   constraints, the postings floor) holds for a committed schema
//!   exactly as it holds for a WAL-replayed one. No bespoke
//!   mutation seam exists or is needed.
//!
//! The application splits in two halves, because the fresh open and
//! the follow reload need different orderings around the graph swap:
//! [`apply_facts`] runs the redo group against a graph (pure — no
//! `Shared` state), and the store-level ontology state installs with
//! the swap from [`installed_document`], beside the committed-source
//! flag [`crate::ontology::set_committed_source`]. ADR-0719's re-cut is decided once, before either half, by
//! [`resolve`]: the mapping facts always apply, the document only while
//! the `ontology` feature is enabled for the open. A fresh open runs facts on the
//! store's own graph, then installs the state; a follow reload runs
//! facts on the **replacement** graph *before* the swap, so a
//! failing application refuses the reload with the old graph still
//! serving — never a half-applied state.

use relate_executor::Graph;

use crate::{Error, Result, Shared};

/// A store's committed schema with ADR-0719's re-cut of ADR-0649
/// decision 5 already decided: the mapping facts — how the vault
/// loads — unconditionally, the document only when the open's resolved
/// preview set enables `ontology`. Built by [`resolve`], the one place
/// the split is decided; the WAL segment magic, the open tail and the
/// follow reload all read the decided value.
pub(crate) struct ResolvedCommitted {
    pub(crate) graph_type: relate_engine_api::graph_type::GraphTypeSpec,
    pub(crate) indexes: Vec<relate_storage::CommittedIndex>,
    /// The document state this open installs — `None` while the
    /// `ontology` feature is off, whatever the file holds.
    pub(crate) document: Option<String>,
}

/// Decide ADR-0719's split over the open's resolved preview set (the
/// open's union, or the follow reload's carried one).
pub(crate) fn resolve(
    committed: relate_storage::CommittedSchema,
    preview: relate_core::PreviewFeatures,
) -> ResolvedCommitted {
    let relate_storage::CommittedSchema {
        document,
        graph_type,
        indexes,
    } = committed;
    ResolvedCommitted {
        graph_type,
        indexes,
        document: preview
            .enabled(relate_core::PreviewFeature::Ontology)
            .then_some(document),
    }
}

impl ResolvedCommitted {
    /// The graph-facts half against `graph` — [`apply_facts`] over this
    /// schema's own graph type and indexes.
    pub(crate) fn apply_facts(&self, graph: &Graph) -> Result<()> {
        apply_facts(graph, &self.graph_type, &self.indexes)
    }
}

/// The document state a load installs (ADR-0719's re-cut): with a
/// committed schema the file is the document's one source, so the
/// decided document — never a copy an earlier opted-in open checkpointed
/// into the store — is that state; without one, the loaded document is.
/// The open and the follow reload both install it through the paired
/// slot + segment-magic installer, so the two halves never disagree.
pub(crate) fn installed_document(
    committed: Option<&ResolvedCommitted>,
    loaded: Option<String>,
) -> Option<String> {
    match committed {
        Some(committed) => committed.document.clone(),
        None => loaded,
    }
}

/// Apply a store's committed schema at the open tail — after the
/// schema mirror verification, after the WAL replay, before the first
/// connection. Idempotent by construction: every open re-applies the
/// file's facts, which override same-named catalog state the way any
/// later commit would, so a machine whose sidecar predates a file
/// edit converges without a checkpoint and a converged machine is a
/// no-op.
///
/// The document half is not installed here: the open already installed
/// [`installed_document`] with the WAL's segment magic. This marks the
/// committed source present.
pub(crate) fn apply(shared: &Shared, committed: &ResolvedCommitted) -> Result<()> {
    committed.apply_facts(&shared.graph)?;
    crate::ontology::set_committed_source(shared, true);
    Ok(())
}

/// The graph-facts half: the redo group a DDL commit would record —
/// each index's row then its typed detail (the order the DDL path
/// pushes), then the current graph type, whose derived constraints
/// the redo applier re-derives with it. Pure over the graph: no
/// `Shared` slot is touched, so the follow reload can run it against
/// the replacement graph before the swap.
pub(crate) fn apply_facts(
    graph: &Graph,
    graph_type: &relate_engine_api::graph_type::GraphTypeSpec,
    indexes: &[relate_storage::CommittedIndex],
) -> Result<()> {
    // The catalog redo group is the DDL home's own construction
    // (ADR-0649 §6): the op order, the detail shape, the option
    // resolution and the held-row retirement (the committed file is
    // the source and wins, decision 2 — a file edit that retargets or
    // renames an index overrides the machine's stale row the way any
    // later commit would, instead of failing the open on the catalog's
    // duplicate rules) live with `CREATE INDEX` in relate-executor,
    // under one compiler link. This tail keeps only the application.
    let held = graph.named_indexes();
    let facts: Vec<relate_executor::CommittedIndexFact<'_>> = indexes
        .iter()
        .map(|index| relate_executor::CommittedIndexFact {
            name: &index.name,
            detail: &index.detail,
            options: &index.options,
        })
        .collect();
    let ops = relate_executor::committed_catalog_ops(&held, &facts, graph_type)?;
    // Applied through the redo path's own preflight contract: the
    // group's timestamp advances past the loaded state (the applier's
    // ordering invariant), and nothing is appended to the WAL — the
    // advance is in-memory state, recorded durably only by the next
    // publishing checkpoint, whose dirty tracking the applier already
    // marked. A clean session's no-op exit writes nothing (ADR-0646),
    // so an unchanged sidecar simply re-applies at the same +1 on the
    // next open: the advance does not accumulate without a checkpoint.
    // The overflow is the typed error the commit pipeline gives the
    // same counter (never a panic over a corrupt sidecar's u64::MAX).
    let ts = graph
        .commit_ts()
        .checked_add(1)
        .ok_or_else(|| Error::storage("commit timestamp overflow"))?;
    graph.apply_redo(ops, ts)
}
