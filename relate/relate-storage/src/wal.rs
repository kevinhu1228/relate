//! WAL: every commit is a record here, then applied to the graph (ADR-0014).
//! Filesystem WAL is segmented (ADR-0020): append the open file, checkpoint
//! deletes closed segments with `max_lsn <= checkpoint_lsn`.

use std::sync::Arc;
use web_time::Instant;

use relate_core::{Error, Result};
use relate_engine_api::RedoOp;

use crate::vfs::{MemoryVfs, Vfs, VfsFile, VfsOpen};

pub(crate) use crate::version::wal::is_ontology_magic;
/// WAL segment identity header. Shared with native ownership admission so a
/// segment is recognized by one byte string (ADR-0090). The marker lives in
/// the store-version registry (ADR-0127); re-exported for existing sites.
pub use crate::version::wal::CURRENT_MAGIC as MAGIC;
/// Magic of a segment created while the store holds an ontology
/// (ADR-0120 §4), beside [`MAGIC`] on the crate's public path so a fixture
/// that stamps it re-points with the registry. Re-exported for the scanner's
/// corruption check and tests.
#[doc(hidden)]
pub use crate::version::wal::ONTOLOGY_MAGIC;
pub const CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
pub const CHECKPOINT_COMMITS: u64 = 10_000;

pub use relate_engine_api::CommitRecord as WalRecord;

/// The one commit-timestamp advance rule: a record's timestamp is a real
/// one (neither `0` nor the `u64::MAX` sentinel) strictly after the last the
/// log holds. Preflight, append and the segment scan all consult it, each
/// rendering its own refusal.
pub(crate) fn commit_ts_advances(last: u64, commit_ts: u64) -> bool {
    commit_ts != 0 && commit_ts != u64::MAX && commit_ts > last
}

/// Check every redo node/relationship ID, relationship endpoint and pull
/// identity local ID is in `0..i64::MAX` — the one validation, shared by
/// the encoder, the segment scan and [`Wal::validate_redo_ids`].
pub(crate) fn validate_redo_ids(ops: &[RedoOp]) -> Result<()> {
    for op in ops {
        op.validate_ids()?;
    }
    Ok(())
}

/// Where the log stands: the position the next record must advance. A
/// group preflight carries one forward record by record, so each record is
/// checked against its predecessor in the group rather than only against
/// the log's own tip, which only the append moves.
#[derive(Clone, Copy)]
struct Tip {
    lsn: u64,
    commit_ts: u64,
}

impl Tip {
    /// The tip after a record at `lsn` and `commit_ts`.
    fn after(lsn: u64, commit_ts: u64) -> Self {
        Self { lsn, commit_ts }
    }

    /// The LSN the next record takes.
    fn next_lsn(self) -> Result<u64> {
        self.lsn
            .checked_add(1)
            .ok_or_else(|| Error::storage("WAL LSN overflow"))
    }

    fn admits_lsn(self, lsn: u64) -> bool {
        self.lsn.checked_add(1) == Some(lsn)
    }

    fn admits_commit_ts(self, commit_ts: u64) -> bool {
        commit_ts_advances(self.commit_ts, commit_ts)
    }
}

/// Proof that one prospective WAL record was validated and encoded exactly
/// once. The proof owns the encoded ops with the record header stamped in;
/// [`Wal::append_preflighted`] writes those exact bytes as the record frame
/// without re-encoding them.
pub struct WalPreflight {
    lsn: u64,
    commit_ts: u64,
    /// The record's encoding, header stamped in. It also carries whether the
    /// record holds a store-level ontology op (ADR-0120 §3), so
    /// [`Wal::append_preflighted`] applies the §4 rule without re-decoding
    /// the payload: such an op never lands in an `MDBWAL03` segment — the
    /// WAL first rotates to a fresh `MDBWAL04` segment.
    encoded: EncodedOps,
}

impl WalPreflight {
    /// The commit timestamp this proof was stamped with.
    pub fn commit_ts(&self) -> u64 {
        self.commit_ts
    }
}

/// Split of [`Wal::append_commit`]: JSON+write vs durable `sync_all`.
#[derive(Debug, Clone, Copy)]
pub struct AppendCommitStats {
    pub lsn: u64,
    pub encode_write_ns: u64,
    pub sync_ns: u64,
}

pub(super) struct FileWal {
    pub(super) vfs: Arc<dyn Vfs>,
    pub(super) prefix: String,
    pub(super) seg_id: u32,
    pub(super) file: Box<dyn VfsFile>,
    /// Closed segments still on disk: (id, max_lsn, commit_ts).
    pub(super) closed: Vec<(u32, u64, u64)>,
    /// A paging cache for [`Wal::records_after`]: after the last record that
    /// read returned, keyed by its `from_lsn`. The next read with the same
    /// `from_lsn` seeks here instead of rescanning the prefix. It advances
    /// when records are returned, not applied, so it is deliberately not the
    /// follower's applied position (`follow_cursor` below).
    pub(super) page_hint: Option<WalCursor>,
    /// The follower's applied position: after the last record a follower
    /// applied (ADR-0137). Seeded by the read-only open and advanced by
    /// [`Wal::commit_follow_cursor`] once a batch is applied — a poll that
    /// returned records their caller did not apply leaves it untouched.
    pub(super) follow_cursor: Option<WalCursor>,
}

/// Position after the last WAL frame a follower or record reader has consumed.
#[derive(Clone, Copy, Debug)]
pub struct WalCursor {
    pub lsn: u64,
    pub seg_id: u32,
    pub offset: u64,
    pub commit_ts: u64,
}

/// Outcome of one read-only WAL poll (ADR-0137).
#[derive(Debug)]
pub enum WalCatchUp {
    /// No complete frame past the cursor.
    Idle,
    /// Contiguous frames the caller should apply, in LSN order.
    ///
    /// `cursor` is the position after the last record. It is not stored on
    /// the WAL until [`Wal::commit_follow_cursor`]; a failed apply must
    /// leave the previous cursor in place.
    Records {
        records: Vec<WalRecord>,
        cursor: WalCursor,
    },
    /// The cursor cannot be continued. Reload the snapshot and WAL.
    Gap,
}

/// One torn WAL tail trimmed at open (ADR-0114's tolerated cases): the
/// segment and how many bytes of it recovery discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimmedTail {
    pub path: String,
    pub discarded_bytes: u64,
}

pub struct Wal {
    inner: FileWal,
    pub lsn: u64,
    pub bytes: u64,
    pub commits: u64,
    last_commit_ts: u64,
    /// True when the open segment has no bytes appended since the last
    /// [`Wal::sync`] (ADR-0077). Lets `rotate` skip a redundant durability
    /// barrier when the caller already synced this group flush.
    synced: bool,
    /// Physical publication may have happened despite an I/O error. This
    /// handle cannot safely append or recycle again until recovery reopens it.
    poisoned: bool,
    /// Opened for a read-only database (ADR-0136). Append, rotate, recycle,
    /// and torn-tail trim are refused.
    read_only: bool,
    /// Whether the store currently holds an ontology, committed or still
    /// pending in this WAL (ADR-0120 §4). Segments created while set start
    /// with `MDBWAL04`; otherwise `MDBWAL03`. The store layer owns this
    /// state and drives it through [`Wal::set_ontology_held`]; the WAL
    /// itself sets it when it rotates for an ontology op, and defaults it
    /// from the active segment's magic at open.
    ontology_held: bool,
    /// Identity magic of the active segment. An ontology op may only be
    /// appended to an `MDBWAL04` segment (ADR-0120 §4); appending one while
    /// this is `MDBWAL03` rotates to a fresh `MDBWAL04` segment first.
    active_magic: [u8; 8],
    /// The per-record WAL payload cap this handle enforces (ADR-0650): the
    /// bounded encode and the preflight read it at write admission. The
    /// replay scanner does NOT — its frame-length bound is the segment
    /// format's own (`MAX_RECORD_PAYLOAD`), so a store written under a
    /// larger cap still replays under a smaller one. Set at construction
    /// from the store's resolved `wal_payload_limit` (defaulting to
    /// [`Error::WAL_PAYLOAD_CAP_BYTES`]); never mutated after.
    payload_cap: u64,
    /// LABS-903: the source was [`Wal::release_source`]d — the segment
    /// inventory and handles left with it, replaced by one fresh empty
    /// segment. A [`Wal::records_after`] that would need the released
    /// segments (anything below the loaded LSN) refuses instead of
    /// silently answering empty: the loaded history is gone, and a reader
    /// must hear that, not infer "no records" from it.
    /// Caught-up polls (`from_lsn >= lsn`) still answer empty — nothing
    /// can ever be appended to a released WAL.
    source_released: bool,
    /// Test-only count of durability barriers issued; lets the "one barrier per
    /// group flush" invariant be pinned directly (a real fsync is not otherwise
    /// observable without crash simulation).
    #[cfg(test)]
    barrier_calls: u64,
}

/// The largest per-record payload cap the WAL frame format can encode:
/// a record's length field is 32 bits (`u32::from_le_bytes` in the
/// scanner, `payload.len() as u32` at the append), so a cap above this
/// would admit records whose persisted length truncates and the store
/// could never reopen. The one bound, owned beside the frame code it
/// protects — the open-time resolver and every capped constructor
/// consult it (ADR-0650).
pub const MAX_RECORD_PAYLOAD: u64 = u32::MAX as u64;

/// Refuse a payload cap the frame format cannot encode (ADR-0650), so a
/// direct caller of a cap-taking constructor cannot hand the append path a
/// truncating bound — `source` names what the caller configured (this
/// crate's constructors pass "WAL payload cap"; the facade's open-time
/// resolver passes its knob's field/env spelling). One check, one refusal
/// sentence, both layers.
pub fn check_payload_cap(cap: u64, source: &str) -> Result<()> {
    if cap > MAX_RECORD_PAYLOAD {
        return Err(Error::semantic(format!(
            "invalid {source}: a WAL record's length field is 32 bits, \
             so the cap cannot exceed {MAX_RECORD_PAYLOAD} bytes (got {cap} bytes)"
        )));
    }
    Ok(())
}

impl Wal {
    /// The per-record WAL payload cap this handle enforces (ADR-0650) —
    /// the resolved `wal_payload_limit` the store opened with.
    pub fn payload_cap(&self) -> u64 {
        self.payload_cap
    }

    /// Check every redo node/relationship ID, relationship endpoint and pull
    /// identity local ID is in `0..i64::MAX` before persisting or applying a
    /// batch. Invalid IDs return `Error::Storage`; no WAL or graph state is changed.
    ///
    /// ```
    /// use relate_engine_api::RedoOp;
    /// use relate_storage::Wal;
    /// let ops = [RedoOp::CreateNode {
    ///     id: -1, labels: Default::default(), properties: Default::default(),
    /// }];
    /// assert!(Wal::validate_redo_ids(&ops).is_err());
    /// ```
    pub fn validate_redo_ids(ops: &[RedoOp]) -> Result<()> {
        validate_redo_ids(ops)
    }

    /// The log's current position, which a record must advance.
    fn tip(&self) -> Tip {
        Tip::after(self.lsn, self.last_commit_ts)
    }

    /// LABS-903: release this WAL's source — the segment files and, with
    /// them, the last handles into the store they live in (a `.rl` bundle's
    /// host file and its lock) — and move onto `vfs`, the one shared
    /// in-process filesystem the whole released store uses. What survives
    /// is the loaded state a reader can still observe (the LSN, the byte
    /// and commit counters, the last commit timestamp, the ontology flag,
    /// the active segment's magic); what goes is the source's segment
    /// inventory and handles, replaced by a fresh empty segment on `vfs`
    /// — the segment [`write_empty_segment`] returns, the one value the
    /// handle and the id below are built from. A
    /// [`records_after`](Self::records_after) that would need the released
    /// segments refuses — the loaded history left with the source, and a
    /// reader must hear that rather than read "no records" off the
    /// fresh empty segment; only its caught-up polls still answer empty.
    /// This WAL keeps refusing appends exactly as the read-only open that
    /// loaded it set; only a read-only WAL may release (an appender needs
    /// its source).
    pub fn release_source(&mut self, vfs: Arc<dyn Vfs>) -> Result<()> {
        if !self.read_only {
            return Err(Error::storage(
                "only a read-only WAL can release its source (an appender needs it)",
            ));
        }
        // The replacement is a fresh empty segment WRITTEN on the target
        // vfs, never an inventory adopted by a scan: `Wal::open` scans (and
        // can adopt) whatever segments already sit under `prefix`, so a
        // release onto a shared vfs that already holds that prefix would
        // pick up a stranger's segments. The same construction a fresh
        // store's open uses ([`write_empty_segment`]), which hands back
        // the segment it wrote so the append handle opens that value, not
        // a re-derived path.
        let segment = write_empty_segment(&*vfs, &self.inner.prefix)?;
        let file = open_append(&*vfs, &segment)?;
        self.inner = FileWal {
            vfs,
            prefix: self.inner.prefix.clone(),
            seg_id: FIRST_SEGMENT_ID,
            file,
            // A fresh segment has no closed predecessors.
            closed: Vec::new(),
            page_hint: None,
            follow_cursor: None,
        };
        self.source_released = true;
        Ok(())
    }

    pub fn append_commit(&mut self, commit_ts: u64, ops: &[RedoOp]) -> Result<u64> {
        Ok(self.append_commit_with_stats(commit_ts, ops)?.lsn)
    }

    /// Encode + write vs `sync_all` (0 ns on the in-process WAL). Borrows the
    /// ops (like [`append_record`]); a caller that owns them keeps ownership to
    /// apply them without a clone.
    pub fn append_commit_with_stats(
        &mut self,
        commit_ts: u64,
        ops: &[RedoOp],
    ) -> Result<AppendCommitStats> {
        let written = self.append_record(commit_ts, ops)?;
        let sync_ns = self.sync()?;
        Ok(AppendCommitStats {
            lsn: written.lsn,
            encode_write_ns: written.encode_write_ns,
            sync_ns,
        })
    }

    /// Append a WAL record without `sync_all` (ADR-0019 group commit).
    ///
    /// Borrows the ops: the file backend only encodes them, so the hot
    /// group-commit path pays no deep clone (ADR-0063).
    pub fn append_record(&mut self, commit_ts: u64, ops: &[RedoOp]) -> Result<AppendCommitStats> {
        self.ensure_writable()?;
        let proof = self.preflight_record(self.tip().next_lsn()?, commit_ts, ops)?;
        self.append_preflighted(proof)
    }

    /// Append a previously validated, encoded record. Writes the proof's
    /// owned payload as the frame as-is: no JSON is re-encoded and no size is
    /// re-checked here.
    ///
    /// ADR-0120 §4: a record carrying an ontology op never lands in an
    /// `MDBWAL03` segment — the WAL first rotates to a fresh `MDBWAL04`
    /// segment.
    pub fn append_preflighted(&mut self, proof: WalPreflight) -> Result<AppendCommitStats> {
        self.ensure_writable()?;
        let WalPreflight {
            lsn,
            commit_ts,
            encoded,
        } = proof;
        let tip = self.tip();
        if !tip.admits_lsn(lsn) || !tip.admits_commit_ts(commit_ts) {
            return Err(Error::storage("stale WAL preflight proof"));
        }
        if encoded.ontology_op() && !is_ontology_magic(&self.active_magic) {
            self.rotate_for_ontology_op()?;
        }
        let t0 = Instant::now();
        // The encoding time measured at admission folds into
        // `encode_write_ns`, so that metric stays the record's encode + write
        // cost.
        let encode_ns = encoded.encode_ns();
        let payload = encoded.payload();
        let len = payload.len() as u32;
        let crc = crc32fast::hash(payload);
        if let Err(e) = (|| {
            self.inner.file.write_all(&crc.to_le_bytes())?;
            self.inner.file.write_all(&len.to_le_bytes())?;
            self.inner.file.write_all(payload)
        })() {
            self.poisoned = true;
            return Err(e);
        }
        self.lsn = lsn;
        self.bytes += 8 + payload.len() as u64;
        let encode_write_ns = encode_ns + t0.elapsed().as_nanos() as u64;
        self.commits += 1;
        self.last_commit_ts = commit_ts;
        // Bytes were appended since the last barrier.
        self.synced = false;
        Ok(AppendCommitStats {
            lsn: self.lsn,
            encode_write_ns,
            sync_ns: 0,
        })
    }

    /// Validate and encode the exact prospective record once, returning an
    /// owned proof. Callers planning a group pass the assigned LSN for each
    /// candidate. A caller that already holds the ops' one encoding (the
    /// commit path encodes at admission) uses [`Wal::preflight_encoded`];
    /// this entry point encodes first and shares every other step.
    ///
    /// ```
    /// use relate_storage::Wal;
    /// let mut wal = Wal::memory();
    /// let ops = [];
    /// let proof = wal.preflight_record(1, 1, &ops).unwrap();
    /// assert_eq!(wal.lsn, 0); // preflight never appends
    /// assert_eq!(wal.append_preflighted(proof).unwrap().lsn, 1);
    /// wal.sync().unwrap();
    /// assert_eq!(wal.replay(0).unwrap().len(), 1);
    /// ```
    pub fn preflight_record(
        &self,
        lsn: u64,
        commit_ts: u64,
        ops: &[RedoOp],
    ) -> Result<WalPreflight> {
        self.preflight_encoded(
            lsn,
            commit_ts,
            EncodedOps::encode_unmetered(ops, self.payload_cap)?,
        )
    }

    /// [`Wal::preflight_record`] over an existing encoding: checks the
    /// prospective LSN and timestamp, stamps the header into `encoded` and
    /// encodes nothing. The encoding carries its ops' validation and
    /// ontology fact, established once by [`EncodedOps::encode`], so no
    /// typed ops are taken and none can disagree with the body.
    ///
    /// ```
    /// use relate_core::tokens::WorkspaceCharge;
    /// use relate_storage::{EncodedOps, Wal};
    /// let mut wal = Wal::memory();
    /// let mut charge = WorkspaceCharge::empty();
    /// let encoded = EncodedOps::encode(&[], &mut charge, wal.payload_cap()).unwrap();
    /// let proof = wal.preflight_encoded(1, 1, encoded).unwrap();
    /// assert_eq!(wal.append_preflighted(proof).unwrap().lsn, 1);
    /// ```
    pub fn preflight_encoded(
        &self,
        lsn: u64,
        commit_ts: u64,
        encoded: EncodedOps,
    ) -> Result<WalPreflight> {
        self.preflight_after(self.tip(), lsn, commit_ts, encoded)
    }

    /// Preflight a group of encodings in order, numbering them from the
    /// log's tip: each record is checked against the one before it in the
    /// group (not only against the log's tip, which only the append moves),
    /// so a group whose own timestamps do not advance is refused before any
    /// of it is appended. `records` pairs each commit timestamp with its
    /// encoding, and the proofs come back in the same order.
    ///
    /// ```
    /// use relate_core::Error;
    /// use relate_storage::{EncodedOps, Wal};
    /// let wal = Wal::memory();
    /// let encode = || EncodedOps::encode_unmetered(&[], Error::WAL_PAYLOAD_CAP_BYTES).unwrap();
    /// // The second timestamp does not advance past the first.
    /// assert!(wal.preflight_group([(5, encode()), (5, encode())]).is_err());
    /// assert_eq!(wal.preflight_group([(5, encode()), (6, encode())]).unwrap().len(), 2);
    /// ```
    pub fn preflight_group(
        &self,
        records: impl IntoIterator<Item = (u64, EncodedOps)>,
    ) -> Result<Vec<WalPreflight>> {
        let mut tip = self.tip();
        let records = records.into_iter();
        let mut proofs = Vec::with_capacity(records.size_hint().0);
        for (commit_ts, encoded) in records {
            let lsn = tip.next_lsn()?;
            proofs.push(self.preflight_after(tip, lsn, commit_ts, encoded)?);
            tip = Tip::after(lsn, commit_ts);
        }
        Ok(proofs)
    }

    fn preflight_after(
        &self,
        tip: Tip,
        lsn: u64,
        commit_ts: u64,
        mut encoded: EncodedOps,
    ) -> Result<WalPreflight> {
        self.ensure_writable()?;
        if !tip.admits_lsn(lsn) {
            return Err(Error::storage("WAL LSN must advance"));
        }
        if !tip.admits_commit_ts(commit_ts) {
            return Err(Error::storage(format!(
                "WAL commit timestamp {commit_ts} must advance past {} and be below u64::MAX",
                tip.commit_ts
            )));
        }
        // The append boundary enforces the store's own resolved cap
        // (ADR-0650): a caller that encoded against another bound — the
        // uncapped default entry, or a direct construction — cannot write
        // a frame this store's admission would have refused. One length
        // comparison, no re-encode.
        let len = encoded.payload().len() as u64;
        if len > self.payload_cap {
            return Err(Error::capacity_wal_payload(len, self.payload_cap));
        }
        encoded.stamp(lsn, commit_ts);
        Ok(WalPreflight {
            lsn,
            commit_ts,
            encoded,
        })
    }

    fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            Err(Error::storage("database is read-only"))
        } else if self.poisoned {
            Err(Error::storage("uncertain WAL outcome; close and reopen"))
        } else {
            Ok(())
        }
    }

    /// Durability barrier. No-op (0 ns) for a non-durable VFS. Durable
    /// backends use the platform's cheapest correct barrier (ADR-0077).
    pub fn sync(&mut self) -> Result<u64> {
        self.ensure_writable()?;
        if !self.inner.vfs.durable() {
            self.synced = true;
            return Ok(0);
        }
        let t1 = Instant::now();
        if let Err(e) = self.inner.file.durability_barrier() {
            self.poisoned = true;
            return Err(e);
        }
        #[cfg(test)]
        {
            self.barrier_calls += 1;
        }
        self.synced = true;
        Ok(t1.elapsed().as_nanos() as u64)
    }

    /// Whether durable bytes have been appended since the last barrier.
    pub fn needs_sync(&self) -> bool {
        self.inner.vfs.durable() && !self.synced
    }

    /// The released-WAL history guard (LABS-903): the one statement every
    /// record reader passes. After [`Wal::release_source`] the segment
    /// inventory is gone — a read that would touch segments would
    /// silently answer from the fresh empty one, so it refuses, naming
    /// the release (the same fail-closed posture as every other record
    /// reader). [`records_after`](Self::records_after)
    /// keeps its caught-up carve-out above the guard (a poll at or past
    /// the loaded LSN is genuine: nothing can be appended post-release),
    /// and [`poll_follow`](Self::poll_follow)'s `Idle` answer stays, for
    /// the same reason.
    fn require_live_history(&self) -> Result<()> {
        if self.source_released {
            return Err(Error::storage(
                "the WAL source was released (an ephemeral open): the record history below the \
                 loaded LSN left with it",
            ));
        }
        Ok(())
    }

    /// Replay every record with `lsn > from_lsn` from the segment files.
    /// Refuses on a released WAL — the history left with the source.
    pub fn replay(&self, from_lsn: u64) -> Result<Vec<WalRecord>> {
        self.require_live_history()?;
        replay_dir(&*self.inner.vfs, &self.inner.prefix, from_lsn)
    }

    /// Internal recovery cursor: validates every frame, including those at or
    /// below the checkpoint, and transfers each newer record to the caller.
    /// Refuses on a released WAL — the history left with the source.
    pub(crate) fn for_each_after(
        &self,
        from_lsn: u64,
        mut apply: impl FnMut(WalRecord) -> Result<()>,
    ) -> Result<()> {
        self.require_live_history()?;
        scan_dir(&*self.inner.vfs, &self.inner.prefix, from_lsn, &mut apply)
    }

    /// Records with `lsn > from_lsn`, at most `limit`.
    ///
    /// Caught-up polls (`from_lsn >=` current LSN) and `limit == 0` return
    /// empty without opening files. File WAL skips closed segments whose
    /// `max_lsn` is already behind the cursor and seeks past the last
    /// delivered record.
    pub fn records_after(&mut self, from_lsn: u64, limit: usize) -> Result<Vec<WalRecord>> {
        if limit == 0 || from_lsn >= self.lsn {
            return Ok(Vec::new());
        }
        // The caught-up early return above is genuine; anything below the
        // loaded LSN needs the released segments, so the one guard every
        // record reader passes refuses here too.
        self.require_live_history()?;
        records_after_file(&mut self.inner, from_lsn, limit)
    }

    /// Read complete frames the writer appended after this handle's cursor
    /// (ADR-0137). Does not trim or create segments.
    ///
    /// `Gap` means a segment this cursor still needs has disappeared, or the
    /// active segment shrank under the cursor. The caller reloads from the
    /// snapshot. A follower that has already applied `checkpoint_lsn` retargets
    /// onto the WAL that remains instead of reporting a gap.
    pub fn poll_follow(&mut self, checkpoint_lsn: u64) -> Result<WalCatchUp> {
        if !self.read_only {
            return Err(Error::storage("follow poll requires a read-only WAL"));
        }
        let ids = list_segment_ids(&*self.inner.vfs, &self.inner.prefix)?;
        let cursor = self.inner.follow_cursor.unwrap_or(WalCursor {
            lsn: self.lsn,
            seg_id: self.inner.seg_id,
            offset: MAGIC.len() as u64,
            commit_ts: self.last_commit_ts,
        });
        // The handle's own policy: a follower that has not yet applied the
        // checkpoint, and whose segment is gone, reloads from the snapshot
        // instead of retargeting onto the WAL that remains. Every other
        // verdict — including the cursor's segment being gone for a
        // follower that has applied the checkpoint — is `follow_walk`'s.
        if !ids.contains(&cursor.seg_id) && self.lsn < checkpoint_lsn {
            return Ok(WalCatchUp::Gap);
        }
        // The segment walk lives in `scan.rs`; this handle owns the cursor
        // state and the catch-up bookkeeping.
        match follow_walk(&*self.inner.vfs, &self.inner.prefix, &ids, cursor)? {
            FollowOutcome::Records { records, next } => Ok(WalCatchUp::Records {
                records,
                cursor: next,
            }),
            FollowOutcome::Idle { next } => {
                self.commit_follow_cursor(next);
                Ok(WalCatchUp::Idle)
            }
            FollowOutcome::Gap => Ok(WalCatchUp::Gap),
        }
    }

    /// Store the position a poll reports: the cursor returned by
    /// [`Wal::poll_follow`] once every record in that batch has been
    /// applied, and the resting position an `Idle` poll carries.
    pub fn commit_follow_cursor(&mut self, cursor: WalCursor) {
        self.lsn = cursor.lsn;
        self.last_commit_ts = cursor.commit_ts;
        self.inner.seg_id = cursor.seg_id;
        self.inner.follow_cursor = Some(cursor);
    }

    pub fn should_checkpoint(&self) -> bool {
        self.bytes >= CHECKPOINT_BYTES || self.commits >= CHECKPOINT_COMMITS
    }

    /// Closed segments still waiting for a dump to recycle them — the
    /// backlog the writer's back-pressure budget is measured in.
    pub fn closed_segments(&self) -> usize {
        self.inner.closed.len()
    }

    pub fn has_closed_segments(&self) -> bool {
        self.closed_segments() > 0
    }

    /// Open segment has records, or a closed segment is waiting for dump.
    pub fn has_uncheckpointed(&self) -> bool {
        self.commits > 0 || self.has_closed_segments()
    }

    /// ADR-0120 §4: tell the WAL whether the store currently holds an
    /// ontology — committed, or still pending in the WAL. Segments created
    /// while `held` is set start with `MDBWAL04`; otherwise `MDBWAL03`
    /// (ADR-0120 §8: after the ontology is dropped and a checkpoint
    /// publishes, new segments are `MDBWAL03` again). The store layer owns
    /// this state; the WAL also sets it itself when it rotates for an
    /// ontology op, and defaults it from the active segment's magic at
    /// open.
    pub fn set_ontology_held(&mut self, held: bool) {
        self.ontology_held = held;
    }

    /// Whether this WAL currently creates `MDBWAL04` segments (ADR-0120 §4).
    pub fn ontology_held(&self) -> bool {
        self.ontology_held
    }

    /// LSN and `commit_ts` of the latest **closed** segment (`:memory:`: the
    /// whole log). Pin this before releasing the WAL mutex; do not read the
    /// graph while the mutex is held (dump holds a graph read lock then
    /// waits for the mutex).
    pub fn checkpoint_pin(&self) -> (u64, u64) {
        self.inner
            .closed
            .last()
            .map(|(_, lsn, ts)| (*lsn, *ts))
            .unwrap_or((self.lsn, self.last_commit_ts))
    }

    /// Delete closed segments with `lsn <= checkpoint_lsn`.
    pub fn recycle(&mut self, checkpoint_lsn: u64) -> Result<()> {
        self.ensure_writable()?;
        let f = &mut self.inner;
        for (id, max_lsn, _) in &f.closed {
            if *max_lsn <= checkpoint_lsn {
                let path = segment_path(&f.prefix, *id);
                if let Err(e) = f.vfs.remove_file(&path) {
                    self.poisoned = true;
                    return Err(e);
                }
            }
        }
        f.closed.retain(|(_, max_lsn, _)| *max_lsn > checkpoint_lsn);
        // A cursor survives only while its segment is the active one or is
        // still closed. Only the page hint is ever set on an append handle
        // (the follower cursor lives on read-only handles), but both fields
        // answer the same rule.
        let live = |c: &WalCursor| {
            c.seg_id == f.seg_id || f.closed.iter().any(|(id, _, _)| *id == c.seg_id)
        };
        f.page_hint = f.page_hint.filter(live);
        f.follow_cursor = f.follow_cursor.filter(live);
        Ok(())
    }
}

mod encoded;
mod open;
mod rotation;
mod scan;
pub(crate) use scan::parse_seg_name;
use scan::*;

pub use encoded::{EncodedOps, PayloadTally};

/// Segment count under `prefix` (ADR-0165). Checkpoint recycles every
/// segment it covers, so each remaining segment may hold commits past the
/// last checkpoint — the cold `store_info` staleness hint. A missing prefix
/// reads as zero segments.
// The only caller is the wasm-gated `store_info`; on wasm32 storage builds
// this would be dead code.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn segment_count(vfs: &dyn Vfs, prefix: &str) -> Result<u32> {
    let ids = list_segment_ids(vfs, prefix)?;
    Ok(u32::try_from(ids.len()).unwrap_or(u32::MAX))
}

#[cfg(test)]
#[path = "wal/tests.rs"]
mod tests;
