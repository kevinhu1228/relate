//! The open/replay cluster (ADR-0014): load the snapshot, open the WAL at
//! its checkpoint LSN, stream the validated records after it, and fold the
//! store-level ontology state the walk passes (ADR-0120). The write side —
//! checkpoint publication — lives in `checkpoint.rs`; both paths reach a
//! codec's behavior through the one ops table in `codec`.

use relate_core::{Error, Result};
use relate_engine_api::{OntologyOp, SnapshotGraph};

use crate::codec::codec_ops;
use crate::snapshot::{self, LoadedSnapshot};
use crate::store_config::StoreConfig;
use crate::wal::Wal;
use crate::{codec, version, SnapshotCodecKind, StoreTarget};

/// A fresh snapshot load of a store — the guarded preamble
/// ([`load_snapshot_with_schema_guard`]) included, like every other
/// fresh load: a drifted `.relate/schema/` mirror refuses here too.
///
/// The snapshot-only materialization boundary: no WAL is replayed here, so
/// this path completes its own indexes (the no-replay half of the split
/// [`replay_after_ontology`] owns for opens that do replay). One completion
/// per path — `finish_restore` in the codec tail builds adjacency in one
/// pass and emits its durable folded shape (ADR-0608).
pub fn load<G: SnapshotGraph>(target: &StoreTarget) -> Result<G> {
    let graph: G = load_snapshot_with_schema_guard(target)?.0.graph;
    graph.rebuild_indexes();
    Ok(graph)
}

/// Load the snapshot and its checkpoint LSN from one manifest read
/// (0 when no manifest exists yet), plus the version marker the codec
/// loader decoded (ADR-0127 Decision 2: detection costs no extra I/O)
/// and the ontology document the snapshot carries (ADR-0120; `None`
/// when the store holds none). The store-committed config reads once
/// at the top, codec-agnostically (ADR-0719): the whole file validates
/// in its one reader, the locator threads into the markdown arm's
/// committed-ontology discovery, and the parsed config returns BESIDE
/// the codec's snapshot — a fact about the store root, never a field a
/// codec loader fills.
fn load_with_checkpoint_lsn<G: SnapshotGraph>(
    target: &StoreTarget,
) -> Result<(LoadedSnapshot<G>, StoreConfig)> {
    let config = crate::store_config::read(target)?;
    let locator = config.markdown_ontology();
    let loaded = match target.codec {
        SnapshotCodecKind::Parquet => snapshot::load_with_checkpoint_lsn::<G>(target),
        SnapshotCodecKind::Json => codec::json::load_with_checkpoint_lsn::<G>(target),
        SnapshotCodecKind::Markdown => {
            codec::markdown::load_with_checkpoint_lsn::<G>(target, locator)
        }
        SnapshotCodecKind::Rkyv => codec::rkyv::load_with_checkpoint_lsn::<G>(target),
        SnapshotCodecKind::Vortex => codec::vortex::load_with_checkpoint_lsn::<G>(target),
    }?;
    Ok((loaded, config))
}

/// The guarded open preamble every fresh snapshot load shares — the two
/// open flows and [`load`]: the snapshot load, then the schema text
/// mirror's drift guard (ADR-0481 §4) against the state that load
/// restored — before the WAL is opened or replayed, so a refusal leaves
/// every durable byte untouched.
/// [`crate::schema_files::verify_open_schema_files`]'s own doc carries
/// the guard's rationale. [`load_with_wal`] deliberately skips this
/// preamble: it re-loads a base for a WAL the caller already holds, not
/// a fresh open.
fn load_snapshot_with_schema_guard<G: SnapshotGraph>(
    target: &StoreTarget,
) -> Result<(LoadedSnapshot<G>, StoreConfig)> {
    let (loaded, config) = load_with_checkpoint_lsn::<G>(target)?;
    crate::schema_files::verify_open_schema_files(
        target,
        &loaded.graph,
        loaded.ontology.as_deref(),
    )?;
    Ok((loaded, config))
}

/// The codec-owned open tail, through the codec's one ops table
/// ([`codec_ops`]): prove the loaded base safe for replay (the dirty-WAL
/// guard, ADR-0406 §5 — with WAL records past the checkpoint LSN, a
/// codec whose durable form can change underneath it refuses the open
/// instead of corrupting the base), then run the load's deferred
/// open-time action — the markdown re-baseline over externally-edited
/// vaults, the only deferred action today. The classic codecs have no
/// such window, admit every replay, and defer nothing. The read-only
/// open calls this with `None` — the guard alone, no deferred action;
/// the writable open passes the action the load deferred.
fn finish_open(
    target: &StoreTarget,
    wal: &Wal,
    checkpoint_lsn: u64,
    deferred: Option<snapshot::DeferredOpenAction>,
) -> Result<()> {
    (codec_ops(target.codec).finish_open)(
        target,
        codec::ReplayWindow {
            wal_lsn: wal.lsn,
            checkpoint_lsn,
        },
        deferred,
    )
}

/// The codec-owned post-open sweep, through the codec's one ops table
/// ([`codec_ops`]): the Parquet codec retires store objects its newest
/// manifest orphaned (ADR-0089); the file-per-checkpoint codecs rewrite
/// their image wholesale and have nothing to sweep.
fn sweep_after_open(target: &StoreTarget) -> Result<()> {
    (codec_ops(target.codec).sweep_after_open)(target)
}

/// Open a store: load snapshot, then stream validated WAL records (ADR-0014).
///
/// The snapshot is loaded and validated *before* [`Wal::open`] may repair a
/// torn tail: a store written by a newer Relate (unsupported snapshot
/// `format_version`, JSON `value_encoding`, or read-only marker) fails open
/// with every WAL segment byte untouched (ADR-0114 Decision 2).
///
/// A supported-older store is migrated to the current format before the
/// first query is served (ADR-0127: migrate-on-open, hands-off,
/// forward-only); see [`open_store_with_report`].
pub fn open_store<G: SnapshotGraph + relate_engine_api::CheckpointDirtyMarks>(
    target: &StoreTarget,
) -> Result<(G, Wal)> {
    let opened = open_store_with_report(target, Error::WAL_PAYLOAD_CAP_BYTES)?;
    Ok((opened.store.graph, opened.store.wal))
}

/// [`open_store`] for a read-only handle (ADR-0136).
///
/// Skips migrate-on-open, orphan sweep, and torn-tail trim. Retries when the
/// manifest changes during the load.
pub fn open_store_readonly<G: SnapshotGraph>(target: &StoreTarget) -> Result<(G, Wal)> {
    let opened = open_store_readonly_with_ontology::<G>(target, Error::WAL_PAYLOAD_CAP_BYTES)?;
    Ok((opened.graph, opened.wal))
}

/// [`open_store_readonly`] plus the store's current ontology document
/// (ADR-0120), folded exactly as in [`open_store_with_report`], at the
/// store's resolved per-record payload cap (ADR-0650).
#[doc(hidden)]
pub fn open_store_readonly_with_ontology<G: SnapshotGraph>(
    target: &StoreTarget,
    payload_cap: u64,
) -> Result<ReadonlyStore<G>> {
    const ATTEMPTS: u32 = 8;
    let mut last_err = None;
    for attempt in 0..ATTEMPTS {
        let before = manifest_stamp(target)?;
        match open_store_readonly_once(target, payload_cap) {
            Ok(opened) => {
                let after = manifest_stamp(target)?;
                if before == after {
                    return Ok(opened);
                }
                // A successful but unstable attempt supersedes any earlier
                // failure: exhaustion must report the instability, not a
                // stale error from a different attempt.
                last_err = None;
            }
            Err(e) => last_err = Some(e),
        }
        if attempt + 1 < ATTEMPTS {
            #[cfg(not(target_arch = "wasm32"))]
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Err(last_err
        .unwrap_or_else(|| Error::storage("read-only open could not observe a stable snapshot")))
}

/// Open the WAL read-only at the published checkpoint, without loading the
/// snapshot.
///
/// [`Wal::poll_follow`] refuses an append handle. A writer that has just
/// checkpointed already holds the graph that snapshot describes, so it can
/// swap in this WAL and keep the graph.
pub fn open_follower_wal(target: &StoreTarget, payload_cap: u64) -> Result<Wal> {
    let checkpoint_lsn = crate::published_checkpoint_lsn(target)?;
    let (vfs, prefix) = target.wal_vfs();
    Wal::open_readonly(vfs, prefix, checkpoint_lsn, payload_cap)
}

/// Open the WAL for append at the published checkpoint, without loading
/// the snapshot.
///
/// [`Wal::open`] rescans `bytes` and `commits` and trims a torn tail. A
/// follower that has applied through the tip swaps this handle in and
/// keeps the loaded graph (ADR-0440).
pub fn open_writer_wal(target: &StoreTarget, payload_cap: u64) -> Result<Wal> {
    open_writer_wal_notifying(target, payload_cap, &mut |_| {})
}

/// [`open_writer_wal`] that hands each torn tail it trims (ADR-0114) to
/// `on_trim` the moment the trim is durable, for the promoting caller to
/// report even when a later step fails. The doc-hidden notifying twin,
/// mirroring [`Wal::open`] / [`Wal::open_notifying`].
#[doc(hidden)]
pub fn open_writer_wal_notifying(
    target: &StoreTarget,
    payload_cap: u64,
    on_trim: &mut dyn FnMut(&crate::TrimmedTail),
) -> Result<Wal> {
    let checkpoint_lsn = crate::published_checkpoint_lsn(target)?;
    let (vfs, prefix) = target.wal_vfs();
    Ok(Wal::open_notifying(vfs, prefix, checkpoint_lsn, payload_cap, on_trim)?.0)
}

fn manifest_stamp(target: &StoreTarget) -> Result<Option<Vec<u8>>> {
    // The one Option-returning checkpoint-image read, stamped through
    // the codec's own `checkpoint_image` — the file that codec's writer
    // actually rewrites — so the before/after comparison observes the
    // image a concurrent checkpoint really touches (`None` when the
    // store has no image yet).
    snapshot::get_object_opt(target, target.codec.checkpoint_image())
}

fn open_store_readonly_once<G: SnapshotGraph>(
    target: &StoreTarget,
    payload_cap: u64,
) -> Result<ReadonlyStore<G>> {
    let (
        LoadedSnapshot {
            graph,
            checkpoint_lsn,
            ontology,
            committed,
            ..
        },
        config,
    ) = load_snapshot_with_schema_guard::<G>(target)?;
    let (wal_vfs, wal_prefix) = target.wal_vfs();
    let wal = Wal::open_readonly(wal_vfs, wal_prefix, checkpoint_lsn, payload_cap)?;
    // The read-only open tail: the one call with no deferred action —
    // for the markdown codec that is exactly the dirty-WAL guard
    // (`markdown::finish_open` runs its guard before any deferred
    // action); the classic codecs admit every replay.
    finish_open(target, &wal, checkpoint_lsn, None)?;
    let ontology = replay_after_ontology(&graph, &wal, checkpoint_lsn, ontology)?;
    Ok(ReadonlyStore {
        graph,
        wal,
        ontology,
        committed,
        config,
    })
}

/// The open path's report: what a writable open did beyond loading — the
/// version migrations it ran (ADR-0127) and the torn WAL tails recovery
/// trimmed (ADR-0114). Open-time output, never handle state: the opener
/// reports it once and drops it.
#[doc(hidden)]
#[derive(Default)]
pub struct OpenReport {
    /// ADR-0127's migration trace — internal to `relate-storage` (the
    /// crate has no logging facility, so it surfaces only through this
    /// channel; its `Display` impl is the trace line a future logging
    /// facility would emit on open).
    pub(crate) migrations: version::MigrationReport,
    /// The torn tails this open trimmed (ADR-0114), for the opener to
    /// report — empty when recovery found none.
    pub trimmed_tails: Vec<crate::TrimmedTail>,
}

/// What every open of a durable store hands its caller, named
/// field-by-field so the two adjacent `Option`s cannot be confused
/// positionally and a new field stops being positional churn at
/// every caller: the graph, the WAL, the checkpointed ontology
/// document, the store's committed schema (ADR-0649 — `None` for
/// every store whose format defines no committed schema files), and
/// the open report.
pub struct OpenedStore<G: SnapshotGraph> {
    /// The opened store itself — the read-only family's carrier,
    /// declared once: the writable open wraps it with the report,
    /// never a second spelling of the same fields.
    pub store: ReadonlyStore<G>,
    pub report: OpenReport,
}

/// The read-only family's answer: the same handoff minus the report —
/// a read-only open never migrates or trims, so it reports nothing.
pub struct ReadonlyStore<G: SnapshotGraph> {
    pub graph: G,
    pub wal: Wal,
    pub ontology: Option<String>,
    pub committed: Option<crate::snapshot::CommittedSchema>,
    /// The store's committed config (ADR-0719), read once at the top
    /// of the load — the default (empty) contract for every store whose
    /// root carries no `relate.yaml`. The facade's open unions its preview
    /// declaration into the resolved set; a Follow reload carries it
    /// but does not re-consult it (the dialect set is the open's
    /// own, frozen on the services bundle).
    pub config: StoreConfig,
}

/// [`open_store`] plus the store's current ontology document (ADR-0120)
/// and the open report — the one report-returning name in the family: the
/// opener reads `report.trimmed_tails` (ADR-0114) off the named outcome,
/// and the migration trace stays crate-internal (ADR-0127 Decision 8 —
/// the crate has no logging facility, so its `Display` impl is the trace
/// line a future logging facility would emit on open).
///
/// ADR-0127 Decisions 2–4: one open flow. The codec loaders report the
/// version marker they decoded, so detection costs no extra I/O; a legacy
/// marker on a durable VFS is then migrated on the handles already open —
/// checkpoint at the current format, rotate to a fresh segment with the
/// current magic, recycle the covered segments. There is no second load,
/// `Wal::open` or replay. Checkpoint publication follows the manifest-last
/// tmp/rename rules (ADR-0089/ADR-0092), so a crash mid-migration leaves
/// the old store intact and the next open re-migrates from scratch.
/// `:memory:` never migrates (Decision 7). A store with an unreadable
/// marker (newer binary, unknown magic) fails at the ADR-0114 gate inside
/// the load, before any byte mutates.
#[doc(hidden)]
pub fn open_store_with_report<G: SnapshotGraph + relate_engine_api::CheckpointDirtyMarks>(
    target: &StoreTarget,
    payload_cap: u64,
) -> Result<OpenedStore<G>> {
    open_store_notifying(target, payload_cap, &mut |_| {})
}

/// [`open_store_with_report`] that also hands each torn tail to `on_trim`
/// the moment [`Wal::open_notifying`] has trimmed it — before the
/// dirty-WAL guard, the replay or the migration checkpoint can fail. The
/// trim is already durable when the loader returns, so a failed open
/// must still surface it (a retry finds nothing left to report);
/// `report.trimmed_tails` lists the same tails for a caller that only
/// needs them after a successful open.
#[doc(hidden)]
pub fn open_store_notifying<G: SnapshotGraph + relate_engine_api::CheckpointDirtyMarks>(
    target: &StoreTarget,
    payload_cap: u64,
    on_trim: &mut dyn FnMut(&crate::TrimmedTail),
) -> Result<OpenedStore<G>> {
    let (
        LoadedSnapshot::<G> {
            graph,
            checkpoint_lsn,
            ontology,
            marker,
            deferred,
            committed,
        },
        config,
    ) = load_snapshot_with_schema_guard::<G>(target)?;
    let (wal_vfs, wal_prefix) = target.wal_vfs();
    let (mut wal, trimmed_tails) =
        Wal::open_notifying(wal_vfs, wal_prefix, checkpoint_lsn, payload_cap, on_trim)?;
    // The writable-open tail (ADR-0406 §5), codec-owned through the ops
    // table: the dirty-WAL guard first, then — no WAL deltas pending
    // over the loaded base — the load's deferred action runs.
    finish_open(target, &wal, checkpoint_lsn, deferred)?;
    let ontology = replay_after_ontology(&graph, &wal, checkpoint_lsn, ontology)?;
    let mut report = OpenReport {
        migrations: version::MigrationReport::default(),
        trimmed_tails,
    };
    if let version::SnapshotMarker::Legacy(legacy) = marker {
        if target.is_fully_durable() {
            migrate_legacy_marker(
                target,
                &graph,
                &mut wal,
                legacy,
                ontology.as_deref(),
                &mut report,
            )?;
        }
    }
    sweep_after_open(target)?;
    Ok(OpenedStore {
        store: ReadonlyStore {
            graph,
            wal,
            ontology,
            committed,
            config,
        },
        report,
    })
}

/// Normalize a legacy marker on a fully-durable store (ADR-0127): the
/// migration checkpoint carries the loaded ontology document so a
/// content-mismatched marker (ADR-0120 §8) is normalized, never dropped;
/// it publishes at the graph's own commit timestamp, like every
/// checkpoint, and reports the marker it stamped — the record names the
/// published fact for both subsystems, never a prediction over a second
/// walk (ADR-0747). Then the WAL rotates to a fresh segment with the
/// current magic and recycles every segment the checkpoint covers — a
/// fully checkpointed tail leaves no commits on the open segment, so
/// `rotate` is a no-op and the open segment, whose magic `Wal::open`
/// already verified as readable, stays active.
fn migrate_legacy_marker<G: SnapshotGraph + relate_engine_api::CheckpointDirtyMarks>(
    target: &StoreTarget,
    graph: &G,
    wal: &mut Wal,
    legacy: version::LegacyMarker,
    ontology: Option<&str>,
    report: &mut OpenReport,
) -> Result<()> {
    // The loaded marker arrives as the one value it is — the named
    // legacy payload, its subsystem and `from` never independent scalars.
    let version::LegacyMarker { subsystem, from } = legacy;
    let published = crate::checkpoint_at(target, graph, wal.lsn, graph.commit_ts(), ontology)?;
    // A codec's marker subsystem is a per-codec constant — the ops table
    // fixes the dump and the load entry fixes the loader — so the
    // published fact's subsystem is the loaded one by construction; the
    // record takes each half from the value that owns it.
    report
        .migrations
        .record(subsystem, from, published.version());
    let cut = wal.rotate()?;
    wal.recycle(cut)
}

/// Materialize the live graph: snapshot + streamed WAL records after `checkpoint_lsn`.
pub fn load_with_wal<G: SnapshotGraph>(target: &StoreTarget, wal: &Wal) -> Result<G> {
    let (
        LoadedSnapshot::<G> {
            graph,
            checkpoint_lsn,
            ..
        },
        _config,
    ) = load_with_checkpoint_lsn::<G>(target)?;
    replay_after(&graph, wal, checkpoint_lsn)?;
    Ok(graph)
}

fn replay_after(
    graph: &dyn relate_engine_api::GraphImport,
    wal: &Wal,
    checkpoint_lsn: u64,
) -> Result<()> {
    replay_after_ontology(graph, wal, checkpoint_lsn, None).map(|_| ())
}

/// [`replay_after`] plus the store-level ontology state (ADR-0120 §1/§3):
/// the snapshot's document folded with every ontology op the replay walks
/// (the last op wins — a set no checkpoint covered yet, or a drop after
/// one). The ops themselves are graph no-ops; the document lives with the
/// store layer.
fn replay_after_ontology(
    graph: &dyn relate_engine_api::GraphImport,
    wal: &Wal,
    checkpoint_lsn: u64,
    snapshot: Option<String>,
) -> Result<Option<String>> {
    let mut ontology = snapshot;
    wal.for_each_after(checkpoint_lsn, |rec| {
        for op in &rec.ops {
            // The executor's typed classifier: a future ontology-affecting
            // redo variant forces a compile-time decision at its enum site,
            // not a silent miss in this fold.
            match op.ontology_op() {
                Some(OntologyOp::Set(document)) => ontology = Some(document.to_owned()),
                Some(OntologyOp::Drop) => ontology = None,
                None => {}
            }
        }
        graph.apply_replayed_redo(rec.ops, rec.commit_ts)
    })?;
    // The one wholesale index rebuild of a replaying open, after the graph
    // is final: `finish_restore` builds adjacency — emitting its durable
    // folded shape in that pass (ADR-0608) — so this site owns the indexes
    // (LABS-1112 — the old flow paid it twice on a snapshot+tail reopen, and
    // once even on a clean one). Unconditional, deliberately: any skip
    // condition has to be right about every shape (a checkpoint can carry
    // rows at lsn 0, and a store can carry constraints with no live nodes —
    // constraint keys must build), and the cheapest honest probe
    // (`live_node_count`) materializes and sorts the node-id list this call
    // walks anyway. The rebuild over an empty graph is a clear plus an empty
    // refill.
    graph.rebuild_indexes();
    Ok(ontology)
}
