//! The transaction cluster: two residents on the same [`OpenTxn`] state — the
//! user's explicit transaction (ADR-0028: pinned snapshot and write overlay,
//! `BEGIN`/`COMMIT`/`ROLLBACK`, the failure epilogue `run_query` shares) and
//! the Bolt session's pipelined write batch (ADR-0642, [`TxnMode::Batch`]:
//! consecutive eligible CREATE-only auto-commit statements sharing one WAL
//! commit at the framed batch's end).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_core::{Error, Result, TransactionClock};
use relate_executor::{
    DetachedPin, QueryResult as ExecResult, SchemaSnapshot, StatementMark, TxMetadata, WriteScratch,
};
use relate_planner::LogicalPlan;
use relate_storage::PayloadTally;

use crate::gate::MixClass;
use crate::{CancelToken, Connection, Value};

mod commit;
#[cfg(test)]
mod tests;

/// Why an open transaction exists (ADR-0642). The explicit `begin()`
/// transaction is the user's: it commits at COMMIT and fails for good on a
/// statement error. The pipelined write batch is the Bolt session's: it
/// absorbs consecutive eligible CREATE-only auto-commit statements of one
/// framed message batch, commits once at that batch's end, and gives up only
/// the failing statement's own redo — so `in_transaction` stays false and a
/// statement error rolls the statement back instead of failing the batch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxnMode {
    Explicit,
    Batch,
}

impl TxnMode {
    /// Whether this mode is the pipelined write batch (ADR-0642) — the one
    /// batch-vs-explicit predicate `write_batch_open`, `in_transaction` and
    /// the batch statement-failure policy read, so no site compares the mode
    /// to a variant directly.
    fn is_batch(self) -> bool {
        matches!(self, TxnMode::Batch)
    }

    /// Whether a transaction in this mode is the one `mode`'s commit
    /// consumes: `commit` never consumes the pipelined write batch, and the
    /// batch's commit never consumes the user's transaction (ADR-0642) —
    /// the one owner check, so no site compares the modes directly.
    fn commits_as(self, mode: TxnMode) -> bool {
        self == mode
    }
}

/// A connection-scoped explicit transaction (ADR-0028), or the pipelined
/// write batch ([`TxnMode::Batch`], ADR-0642) that runs on the same state.
pub(crate) struct OpenTxn {
    mode: TxnMode,
    /// The transaction was opened read-only (ADR-0887): its statements run
    /// under the read access mode until it ends, whatever the connection's
    /// own mode is — a narrowing only, the connection's mode is untouched.
    read_only: bool,
    txn_id: u64,
    /// The transaction's write overlay; `pull_local_alive` and `dispatch`
    /// in the parent module read it too.
    pub(super) scratch: RefCell<WriteScratch>,
    /// The transaction's terminal failure — the one carrier of "this
    /// transaction is uncommittable", the fact [`OpenTxn::refuse_if_failed`]
    /// gates every statement on. The explicit mode stores its authored
    /// refusal ("transaction failed; rollback required", via `fail`);
    /// a batch stores its unrecoverable rollback cause (ADR-0642 §3, via
    /// `abort_statement`'s batch arm) — a batch has no ROLLBACK, so its
    /// refusal names the cause, never the explicit mode's rollback demand.
    /// `None` while the transaction is still committable.
    failure: RefCell<Option<Error>>,
    /// The transaction's snapshot pin: the connection's `Drop` releases
    /// it after joining the worker, a rollback or a commit on its way out.
    pub(super) pin: DetachedPin,
    /// The store's ontology document captured at `BEGIN` (ADR-0121 §3):
    /// the document is store-level state, not graph-snapshot state, so the
    /// transaction's consistent read of it is pinned here — the committed
    /// fallback `db.ontology.get` / `db.ontology.apply` in this
    /// transaction read through the overlay's pending-op override
    /// (ADR-0667). A shared handle (pointer clone), never a
    /// document-sized copy.
    ontology_document: Option<Arc<str>>,
    /// The metadata `tx.setMetaData` attaches: the transaction's own slot,
    /// read by `tx.getMetaData` in every later statement and dropped with
    /// the transaction, so a commit or rollback ends it.
    metadata: TxMetadata,
    /// The explicit transaction's statement-history mixing class
    /// (ADR-0667): the class of the successful statements it has run —
    /// a read or a schema command is [`MixClass::None`] and records
    /// nothing. One cell, not a flag per class: the mixing gate at
    /// admission (`gates_classify_under_guard`) refuses a statement of
    /// the other class, so the transaction's statements all carry one
    /// class and the recorded value never changes once set. The gate
    /// reads it; `settle_statement` records the successful statement's
    /// class. The history is the explicit mode's business alone
    /// (ADR-0667's rule is the explicit-transaction one): a pipelined
    /// write batch records nothing — [`Self::settle_statement`]
    /// records only under [`InFlight::Explicit`] — so a batch's statements
    /// never consult, and never trip, a mixing history.
    mix_class: Cell<MixClass>,
    /// The running tally of the transaction's prospective commit record
    /// (LABS-858). An explicit transaction commits as one WAL record, so
    /// its size is bounded by the store's resolved payload cap (ADR-0650,
    /// `OpenResolved::wal_payload_limit`) from its first statement on
    /// — the tally is what lets a statement that crosses the cap be
    /// refused there, instead of leaving every later statement to run and
    /// the commit to fail. It also owns the redo-log position it has
    /// counted to (its op count), so no second cursor field exists to
    /// drift out of step with it.
    cap_tally: RefCell<PayloadTally>,
    /// The instant the transaction began at, captured once at `BEGIN`: every
    /// statement's clock pin carries it, so `<kind>.transaction()` is one
    /// instant for the whole transaction.
    clock: TransactionClock,
    /// The in-flight statement's pre-state (ADR-0642), one value with three
    /// states: set before the statement runs and taken by the one
    /// statement-failure epilogue ([`OpenTxn::abort_statement`]). The
    /// batch-vs-explicit decision is taken once, when the statement begins —
    /// the epilogues match the value, they do not re-read the mode. A
    /// [`StatementMark`], not a [`ScratchCheckpoint`]: the batch admits only
    /// CREATE-only statements, so the mark's O(statement) image undoes exactly
    /// as much as the full batch clone would.
    in_flight: RefCell<InFlight>,
}

impl OpenTxn {
    /// The mixing class a successful statement of this transaction
    /// performed (ADR-0667) — the history half of the mixing gate.
    pub(crate) fn mix_class_performed(&self) -> MixClass {
        self.mix_class.get()
    }

    /// Record a successful statement's transaction-mixing class into the
    /// history (ADR-0667): the class comes from the admission's
    /// `ResultStamp`, and a failed statement never reaches here (the
    /// transaction is failed and admits nothing further). `None` records
    /// nothing — a read or schema command leaves the history alone — and
    /// the mixing gate has already refused the other class, so the
    /// recorded value never changes once set.
    /// ADR-0667's mixing history is the explicit transaction's rule: a
    /// pipelined write batch shares this `OpenTxn` but keeps no history —
    /// the cell stays [`MixClass::None`] for its whole life, so the
    /// admission gate's mixing arm never refuses a batch statement. The
    /// caller is [`Self::settle_statement`], which records only a
    /// statement whose in-flight value is [`InFlight::Explicit`].
    pub(crate) fn record_statement_class(&self, class: MixClass) {
        if !matches!(class, MixClass::None) {
            self.mix_class.set(class);
        }
    }

    /// Refuse the statement that takes the transaction's prospective commit
    /// record over `payload_cap` (the store's resolved cap, ADR-0650), with
    /// the same refusal the commit would have produced (ADR-0494). Each op
    /// is encoded once, as
    /// the statement that appended it returns, so a statement that stays
    /// under the cap never re-encodes what it already counted. The tally
    /// owns the resume position (its own op count), so there is no second
    /// cursor beside it to keep in step.
    fn check_commit_cap(&self, payload_cap: u64) -> Result<()> {
        let scratch = self.scratch.borrow();
        let cursor = self.cap_tally.borrow().ops_count();
        // The log only grows while a transaction is open: the one path that
        // rolls a batch back, `CALL { … } IN TRANSACTIONS`, is refused
        // inside an explicit transaction. A position past the end is an
        // invariant breach — refused loudly, never read as an empty delta
        // (which would silently undercount the record the commit will
        // encode).
        let delta = scratch.redo_since(cursor).ok_or_else(|| {
            Error::storage(format!(
                "redo log shrank under the commit-cap cursor (position {cursor})"
            ))
        })?;
        let mut tally = self.cap_tally.borrow_mut();
        tally.add(&delta)?;
        let bytes = tally.bytes();
        if bytes > payload_cap {
            return Err(Error::capacity_wal_payload(bytes, payload_cap));
        }
        Ok(())
    }

    /// The failed-transaction gate: the one spelling of the refusal
    /// every statement path raises before touching a failed transaction.
    /// The stored refusal names the mode's own failure — the explicit
    /// mode's rollback demand, or the batch's rollback cause.
    pub(super) fn refuse_if_failed(&self) -> Result<()> {
        if let Some(error) = self.failure.borrow().as_ref() {
            return Err(error.clone());
        }
        Ok(())
    }

    /// Mark the transaction failed: the one failure epilogue shared by
    /// [`Connection::fail_txn`] and the in-transaction statement path.
    /// Stores the explicit mode's authored refusal.
    pub(super) fn fail(&self) {
        *self.failure.borrow_mut() = Some(Error::semantic("transaction failed; rollback required"));
    }

    /// ADR-0642: the statement's pre-state is captured before it runs, so any
    /// failure — including a worker panic that never returns to
    /// `query_in_txn`'s own settle — can restore it. The one place the
    /// batch-vs-explicit decision is read: the epilogues match the value.
    fn begin_statement(&self) {
        *self.in_flight.borrow_mut() = if self.mode.is_batch() {
            InFlight::Batch(Box::new(BatchPreState {
                mark: self.scratch.borrow().mark_statement(),
                tally: self.cap_tally.borrow().clone(),
            }))
        } else {
            InFlight::Explicit
        };
    }

    /// The one statement-failure epilogue (ADR-0642, ADR-0028), matching the
    /// value [`Self::begin_statement`] left: a batched statement's partial
    /// redo must not stay in the batch (auto-commit would have discarded it),
    /// so its captured scratch is restored and the cap tally rewound to its
    /// captured value — the restored log is exactly as long as the tally's
    /// cursor again, so the next statement counts only its own ops, never the
    /// batch's whole redo — while the batch stays alive. An explicit
    /// transaction fails for good. Between statements it is inert.
    fn abort_statement(&self) {
        self.abort_in_flight(self.take_in_flight());
    }

    /// Take the in-flight value, leaving the between-statements state.
    fn take_in_flight(&self) -> InFlight {
        std::mem::replace(&mut *self.in_flight.borrow_mut(), InFlight::Idle)
    }

    /// [`Self::abort_statement`]'s body over a value already taken.
    fn abort_in_flight(&self, in_flight: InFlight) {
        match in_flight {
            InFlight::Batch(pre) => {
                let BatchPreState { mark, tally } = *pre;
                // A rollback this mark cannot finish fails the batch instead:
                // its commit then refuses and the session closes, rather than
                // the failed statement's writes riding the batch to durability.
                match self.scratch.borrow_mut().rollback_statement(mark) {
                    Ok(()) => *self.cap_tally.borrow_mut() = tally,
                    Err(error) => *self.failure.borrow_mut() = Some(error),
                }
            }
            InFlight::Explicit => self.fail(),
            // A statement that failed before it began — a planning error, a
            // panicking worker — never reached `begin_statement`, so the
            // value says nothing about the mode: an explicit transaction
            // still fails for good, and a batch has nothing to roll back.
            InFlight::Idle => {
                if !self.mode.is_batch() {
                    self.fail();
                }
            }
        }
    }

    /// The statement epilogue: a failure hands over to
    /// [`Self::abort_statement`]; a success commits the statement's work
    /// into the batch (its captured pre-state is simply dropped) and —
    /// for an explicit transaction — joins the mixing history
    /// (ADR-0667). The one place the success outcome is discriminated.
    fn settle_statement(&self, result: Result<ExecResult>, class: MixClass) -> Result<ExecResult> {
        let in_flight = self.take_in_flight();
        match (&result, in_flight) {
            (Err(_), in_flight) => self.abort_in_flight(in_flight),
            (Ok(_), InFlight::Explicit) => self.record_statement_class(class),
            // A batch keeps no history (ADR-0667); `Idle` cannot follow a
            // `begin_statement`, so a success there has nothing to record.
            (Ok(_), InFlight::Batch(_) | InFlight::Idle) => {}
        }
        result
    }
}

/// One statement's in-flight pre-state (ADR-0642), the value
/// [`OpenTxn::begin_statement`] leaves and its epilogues take. The
/// batch-vs-explicit choice is made once, at construction; the epilogues
/// match the value instead of re-reading [`OpenTxn::mode`].
enum InFlight {
    /// Between statements: nothing to restore.
    Idle,
    /// An explicit transaction's statement: no rollback image, and a failure
    /// fails the transaction for good.
    Explicit,
    /// A batched statement's pre-state, restored on failure. Boxed: the mark
    /// is a cursor plus the statement state, and the two data-free variants
    /// should not pay for it in every `InFlight` value.
    Batch(Box<BatchPreState>),
}

/// What a batched statement's failure restores: the scratch mark and the
/// commit-cap tally as they stood before the statement ran. The tally covers
/// the whole log at that point (the cap check settles after every
/// statement), so restoring both leaves them in step again.
struct BatchPreState {
    mark: StatementMark,
    tally: PayloadTally,
}

/// The open transaction plus the dispatch decisions already made from it,
/// bundled so `Connection::query_in_txn` stays under
/// `clippy::too_many_arguments` (same trick as `ResultStamp` in `dispatch`):
/// the `begin`-pinned `txn` (the open-transaction invariant, threaded by
/// value instead of re-fetched), the target graph `dispatch_target` derived
/// from it, and the schema snapshot taken under the read guard.
pub(super) struct TxnRun<'a> {
    pub(super) txn: &'a OpenTxn,
    pub(super) target: &'a crate::engines::LiveQuery,
    pub(super) schema: &'a SchemaSnapshot,
    /// The statement's admission-derived mixing class (ADR-0667) —
    /// the fact `settle_statement` records into the explicit
    /// transaction's history after the statement succeeds.
    pub(super) mix_class: MixClass,

    /// The statement's PROFILE sink (ADR-0344 phase 2) — the same fact
    /// `DispatchCtx` holds for the dispatch epilogue, already coerced to
    /// the sink trait in `run_query` (the one coercion site).
    pub(super) profile_metrics: Option<&'a dyn relate_executor::PlanMetricsSink>,
}

impl Connection {
    /// Start an explicit transaction (ADR-0028). Nested `begin` is an error;
    /// an armed pipelined batch (ADR-0642) ends first, so its statements are
    /// committed before the user's transaction starts.
    pub fn begin(&mut self) -> Result<()> {
        self.commit_write_batch()?;
        self.begin_mode(TxnMode::Explicit, false)
    }

    /// Start an explicit transaction whose statements all run under the read
    /// access mode (ADR-0887, ADR-0742): a write is refused at admission with
    /// the AccessMode error, which fails the transaction like any statement
    /// error (ADR-0028), so the caller rolls back. The mode holds until the
    /// transaction ends and narrows only — a connection already armed read
    /// stays read afterwards, and a writable one is writable again.
    ///
    /// ```
    /// # use relate::Database;
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// conn.begin_read_only().unwrap();
    /// assert!(conn.query("CREATE (:N)").unwrap_err().to_string().contains("read access mode"));
    /// conn.rollback().unwrap();
    /// conn.query("CREATE (:N)").unwrap(); // the mode ended with the transaction
    /// ```
    pub fn begin_read_only(&mut self) -> Result<()> {
        self.commit_write_batch()?;
        self.begin_mode(TxnMode::Explicit, true)
    }

    /// Whether the open transaction was started read-only
    /// ([`Self::begin_read_only`]).
    pub(crate) fn txn_is_read_only(&self) -> bool {
        self.txn.as_ref().is_some_and(|txn| txn.read_only)
    }

    /// Open the connection's one transaction state in `mode`: the
    /// explicit-transaction `begin` and the pipelined batch's lazy open
    /// (ADR-0642) share every step but the mode.
    fn begin_mode(&mut self, mode: TxnMode, read_only: bool) -> Result<()> {
        let _read = self.inner.read_guard()?;
        if self.txn.is_some() {
            return Err(Error::semantic("already in a transaction"));
        }
        let pin = self.inner.graph.pin_now()?;
        let snapshot_ts = pin.ts();
        let pin = pin.detach();
        let txn_id = self.inner.next_txn_id.fetch_add(1, Ordering::SeqCst);
        let mut scratch = WriteScratch::new(
            snapshot_ts,
            Arc::clone(&self.inner.next_node_id),
            Arc::clone(&self.inner.next_rel_id),
        );
        // ADR-0797: the user's transaction checks property existence at its
        // commit; the pipelined batch's statements are each auto-commit.
        if !mode.is_batch() {
            scratch.defer_existence_to_commit();
        }
        self.txn = Some(OpenTxn {
            mode,
            read_only,
            txn_id,
            scratch: RefCell::new(scratch),
            failure: RefCell::new(None),
            pin,
            ontology_document: self.inner.ontology.get(),
            metadata: TxMetadata::default(),
            mix_class: Cell::new(MixClass::None),
            cap_tally: RefCell::new(PayloadTally::default()),
            clock: TransactionClock::begin(),
            in_flight: RefCell::new(InFlight::Idle),
        });
        Ok(())
    }

    /// Arm the pipelined write batch (ADR-0642) for one framed message
    /// batch: the eligible CREATE-only auto-commit statements the caller runs
    /// from here until [`Self::commit_write_batch`] share one WAL commit
    /// instead of committing one per statement. Infallible and inert — a
    /// batch opens only on the first eligible statement, and a surface that
    /// never calls this keeps per-statement commits.
    ///
    /// Arming also drops any unreported failure of the batch before it: an
    /// error belongs to the batch that produced it, so a caller that ignored
    /// it does not meet it again on an unrelated batch.
    pub fn begin_write_batch(&mut self) {
        self.write_batch_armed = true;
        self.batch_commit_error.borrow_mut().take();
    }

    /// End the armed pipelined write batch (ADR-0642): commit its statements'
    /// accumulated redo as one WAL commit and disarm. `Ok(None)` when nothing
    /// joined the batch — no bookmark is fabricated. An explicit transaction
    /// is untouched.
    ///
    /// A failure here is re-reported on the next call when it happened
    /// mid-batch: the statements it covered already answered SUCCESS on the
    /// wire, so the batch's end must not read as clean — the session answers
    /// the re-reported error by closing the connection.
    pub fn commit_write_batch(&mut self) -> Result<Option<String>> {
        self.write_batch_armed = false;
        if let Some(error) = self.batch_commit_error.borrow_mut().take() {
            return Err(error);
        }
        if !self.write_batch_open() {
            return Ok(None);
        }
        let result = self.commit_mode(TxnMode::Batch, &CancelToken::new());
        if let Err(error) = &result {
            *self.batch_commit_error.borrow_mut() = Some(error.clone());
        }
        result
    }

    /// The open transaction's mode, if any — the one read of `OpenTxn::mode`
    /// that [`Self::write_batch_open`] and [`Self::in_transaction`] share.
    fn txn_mode(&self) -> Option<TxnMode> {
        self.txn.as_ref().map(|txn| txn.mode)
    }

    /// Apply the pipelined write batch policy (ADR-0642) to `logical`: an
    /// armed batch opens on the first eligible CREATE-only auto-commit
    /// statement, and any other statement ends it (committing what it holds)
    /// so the statement runs on the committed state it expects. One policy,
    /// one predicate — the same answer decides both edges. It lives here with
    /// the batch's other verbs, because it is transaction lifecycle: it opens
    /// and commits `self.txn`.
    pub(super) fn write_batch_policy(&mut self, logical: &LogicalPlan) -> Result<()> {
        // A statement outside any batch keeps the per-statement path
        // (ADR-0642 §4) without asking whether it would have been eligible.
        if !self.write_batch_armed && !self.write_batch_open() {
            return Ok(());
        }
        if relate_planner::plan_is_create_only(logical) {
            // The whole open precondition — armed, and no transaction of any
            // mode open — is `open_write_batch`'s alone.
            self.open_write_batch()?;
        } else {
            // A leading ineligible statement closes a batch that never
            // opened too: the rest of the framed batch commits per statement
            // (ADR-0642 §1).
            self.commit_write_batch()?;
        }
        Ok(())
    }

    /// Whether the connection's open transaction is the pipelined write batch
    /// (ADR-0642) — the one batch-open predicate the commit, the dispatch
    /// policy and the failure epilogue share.
    pub(super) fn write_batch_open(&self) -> bool {
        self.txn_mode().is_some_and(TxnMode::is_batch)
    }

    /// Open the pipelined batch's transaction (ADR-0642). The statement
    /// dispatch calls it for the first eligible statement of an armed batch;
    /// inside an open transaction of any mode it is a no-op, since that
    /// transaction already commits once — and a batch opens only when one
    /// was armed. The whole open precondition lives here; the caller does
    /// not re-derive either half. A store whose commit gate admits no
    /// batch ([`crate::commit::CommitGate::checks`],
    /// a folder store) never opens one: each statement commits on its own.
    pub(super) fn open_write_batch(&mut self) -> Result<()> {
        if self.txn.is_some() || !self.write_batch_armed || self.inner.commit_gate.checks() {
            return Ok(());
        }
        self.begin_mode(TxnMode::Batch, false)
    }

    /// Whether this statement runs as an auto-commit write — the routing
    /// fact's one home: a write route with no transaction open. The
    /// dispatch arm and the row-charge exemption both read this predicate;
    /// neither re-derives the conjunction as control flow.
    pub(super) fn auto_commit_write(&self, write_route: bool) -> bool {
        write_route && self.txn.is_none()
    }

    /// Discard uncommitted writes. Connection drop is implicit rollback.
    ///
    /// A pipelined write batch is not the user's transaction (ADR-0642): its
    /// statements already answered SUCCESS on the wire, so it commits first —
    /// the same order [`Self::begin`] uses — and the rollback finds no
    /// transaction to discard.
    pub fn rollback(&mut self) -> Result<()> {
        self.commit_write_batch()?;
        let Some(txn) = self.txn.take() else {
            return Err(Error::semantic("no transaction"));
        };
        self.inner.graph.release_pin(txn.pin);
        Ok(())
    }

    /// Whether the user's explicit transaction is open. The pipelined write
    /// batch (ADR-0642) is not one: it is the session's own coalescing, so
    /// `in_transaction` stays false for it and no protocol state (the RUN
    /// `qid`, the transaction breach checks, the `db` selection) sees it.
    pub fn in_transaction(&self) -> bool {
        self.txn_mode().is_some_and(|mode| !mode.is_batch())
    }

    /// The failure epilogue for the statement paths a statement error never
    /// reaches — a panicking or unspawnable worker (ADR-0028): the same
    /// mode-aware statement settlement [`Self::query_in_txn`] applies, so a
    /// batched statement's partial redo is rolled back (its captured
    /// pre-state restored; the batch keeps its earlier statements,
    /// ADR-0642) and an explicit transaction fails for good.
    pub(super) fn fail_txn(&mut self) {
        if let Some(txn) = self.txn.as_mut() {
            txn.abort_statement();
        }
    }

    pub(super) fn query_in_txn(
        &self,
        run: TxnRun<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
    ) -> Result<ExecResult> {
        let txn = run.txn;
        txn.refuse_if_failed()?;
        // ADR-0642: a batch captures the statement's pre-state so a failed
        // statement can restore it; `settle_statement` owns the epilogue.
        txn.begin_statement();
        let result = {
            // The transaction's write overlay applies to the writable
            // namespace (`neo4j`, the only one; ADR-0116 §5); a
            // read-only namespace (`system`) keeps a plain read view,
            // ADR-0229 §1. `Connection::statement_view` owns that choice
            // for this path and the notification derivation alike.
            // ADR-0121 §3: the begin-time ontology-document capture is
            // pinned on the view as the committed fallback — the
            // ontology readers override it with the overlay's pending
            // op (read-own-writes, ADR-0667), so a `set` or `drop` this
            // transaction pushed is what they serve.
            let view = Self::statement_view(run.target, Some(&txn.scratch))
                .with_schema(run.schema)
                .with_cancel(Some(token))
                .with_ontology_document(txn.ontology_document.as_deref())
                .with_transaction_clock(txn.clock)
                .with_transaction_metadata(&txn.metadata);
            let request = self.exec_request(logical, params, cypher, run.profile_metrics);
            run.target.execute(&view, &request)
        };
        // The statement's redo is the transaction's, and the transaction
        // commits as one WAL record: a transaction already over the cap can
        // only fail at COMMIT, after every statement still to come has run.
        // Refuse it here, at the statement that crossed (LABS-858) — the
        // check folded into the statement's own result, so the one
        // statement-failure epilogue ([`OpenTxn::abort_statement`]: batch
        // restores the statement and keeps the batch, explicit fails for
        // good) settles every outcome.
        let checked = result.and_then(|r| {
            txn.check_commit_cap(self.inner.resolved.wal_payload_limit)
                .map(|()| r)
        });
        txn.settle_statement(checked, run.mix_class)
    }
}
