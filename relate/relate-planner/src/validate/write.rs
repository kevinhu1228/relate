//! The 42I25 write-classification family: the per-clause answer
//! ([`clause_is_write_by`]), its unbatched refinement
//! ([`clause_is_unbatched_write`]), and the walk-owned facts the
//! composition rule threads — [`WriteHistory`] (the chain's accumulated
//! fact) and [`ClausePosition`] (one clause's position and the history
//! reaching it). Split from the clause-validation walk so the family has
//! one home beside the classification it refines.

use relate_core::{Error, ErrorKind, Result};
use relate_ir::{Clause, Query};

/// The subquery-expression admission's two refusal message bodies —
/// private to this battery: it is their only raiser (one home, one
/// spelling), and the rendered text is pinned contract (ADR-0003's
/// message immutability rule).
const FINISH_IN_SUBQUERY_EXPRESSION_MESSAGE: &str =
    "FINISH is not allowed in a subquery expression";
const WRITES_IN_SUBQUERY_EXPRESSION_MESSAGE: &str =
    "writes are not allowed in subquery expressions";

/// Whether `clause` writes — the write-classification family's per-clause
/// answer, as ONE fold under both policies (conservative and composition). `is_write_procedure` classifies `CALL` targets: the canonical
/// registry-backed predicate, injected by the facade — the procedure
/// registry lives in the executor, which the planner cannot depend on.
/// Every write gate (the `IN TRANSACTIONS` composition rule, the
/// subquery-expression rejection, the §4 namespace gate in
/// `namespaces.rs`) classifies procedures through this one predicate, so
/// no literal procedure name is hardcoded here.
///
/// The clause half is the published per-clause answer
/// ([`crate::clause_mutates_store`]); this function only adds the answers
/// that live below the clause itself — a `CALL { … }` body, a `WHEN`/`ELSE`
/// body, a writes-flagged procedure — which is what the composition rules
/// need. (A nested body is walked here rather than classified outright: a
/// read-only `CALL { … }` body makes no write.) Module-private: its two
/// callers are this family's own folds; cross-module consumers
/// (the expression-body write refusal, the namespace gate) read
/// [`query_contains_write`].
///
/// Parameterized on the per-clause
/// store-mutation predicate it reads at every depth: the conservative
/// clause table ([`crate::clause_mutates_store`], where `LOAD CSV` is a
/// `Write` for the access fold, ADR-0332) or the composition rule's
/// [`crate::clause_kind::clause_writes_store`]. Nested bodies descend
/// with the same predicate, so the two answers never disagree below the
/// top level.
fn clause_is_write_by(
    c: &Clause,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    mutates: fn(&Clause) -> bool,
) -> bool {
    let mut writes = false;
    // The canonical clause-tree walk owns the nested-body descent
    // (`CALL { … }`, `WHEN`/`ELSE`, `FOREACH`): the same predicate applies
    // at every depth, so the two policies never disagree below the top level.
    relate_ir::walk_clauses(
        std::slice::from_ref(c),
        &mut |clause| {
            writes = writes
                || mutates(clause)
                || matches!(clause, Clause::Call { name, .. }
                    if crate::clause_kind::procedure_call_writes(name, is_write_procedure));
        },
        &mut |_| {},
    );
    writes
}

/// Whether a whole expression-subquery body's query contains a write —
/// the subquery-expression admission's write half: every part and `NEXT`
/// stage's clauses under the conservative per-clause table
/// ([`crate::clause_mutates_store`]), each clause's nested bodies
/// descended by [`clause_is_write_by`], procedures classified through
/// the caller's registry predicate. The admission battery
/// ([`reject_subquery_expression_body`]) and the namespace gate read
/// this one answer.
pub(crate) fn query_contains_write(
    query: &Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> bool {
    crate::query_any_clause(query, &mut |c| {
        clause_is_write_by(c, is_write_procedure, crate::clause_mutates_store)
    })
}

/// The subquery-expression body's one admission — the refusal battery
/// every `EXISTS { … }` / `COUNT { … }` / `COLLECT { … }` body runs: no
/// `FINISH` clause anywhere in the chain (its refusal reports first, the
/// chain-composition gate's order), and no write (the
/// [`query_contains_write`] fold, conservative table and nested-body
/// descent, procedures through the caller's registry predicate — the
/// `call_is_write` closure the facade injects for the planner's
/// compile-time gate, the executor's own spelling at its
/// defense-in-depth seam). The planner's `check_subquery_expression` and
/// the executor's `nested_body` (for hand-built IR that bypasses
/// validation) both call this one battery, so the two layers refuse
/// identically by construction, never by parallel maintenance.
pub fn reject_subquery_expression_body(
    query: &Query,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<()> {
    if crate::query_any_clause(query, &mut |clause| matches!(clause, Clause::Finish)) {
        return Err(Error::syntax(format!(
            "{}: {FINISH_IN_SUBQUERY_EXPRESSION_MESSAGE}",
            ErrorKind::InvalidClauseComposition.as_str()
        )));
    }
    if query_contains_write(query, is_write_procedure) {
        return Err(Error::syntax(format!(
            "{}: {WRITES_IN_SUBQUERY_EXPRESSION_MESSAGE}",
            ErrorKind::InvalidClauseComposition.as_str()
        )));
    }
    Ok(())
}

/// Whether `clause` writes outside `CALL { … } IN TRANSACTIONS`'s own
/// batches — the 42I25 refinement over [`clause_is_write_by`]: a batched
/// subquery's own writes run in its batches' own transactions, so they
/// never make their part (or stage) a writing one. The clause-validation
/// loop folds it into the 42I25 history each clause accumulates
/// ([`WriteHistory`]), so a batched subquery is refused after any earlier
/// unbatched write — in its own part's prefix or an earlier stage of the
/// statement's `NEXT` chain. The exclusion is the one canonical per-clause
/// reading ([`crate::clause_kind::clause_is_in_transactions`], as cheap as
/// the inline match it replaces), read before the classification so a
/// batched clause pays no recursive body walk. A `LOAD CSV` (top level or
/// inside a body) is not a write here ([`crate::clause_kind::clause_writes_store`]).
fn clause_is_unbatched_write(
    clause: &Clause,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> bool {
    !crate::clause_kind::clause_is_in_transactions(clause)
        && clause_is_write_by(
            clause,
            is_write_procedure,
            crate::clause_kind::clause_writes_store,
        )
}

/// The 42I25 write history of one `NEXT` chain: whether a write outside
/// `CALL { … } IN TRANSACTIONS`'s own batches precedes the point a
/// validation walk is at. A named fact at every boundary it crosses —
/// never a bare bool, and never `Scope` state: the clause loop owns the
/// running history ([`ClausePosition`]) and folds each clause's
/// unbatched writes into it, the stage driver returns its stage's answer
/// inside its stage validation, and the successor's stage seed carries
/// it — so a writing part precedes a later batched subquery exactly like
/// a write clause does: the chained statement's parts are one statement.
#[must_use = "fold the stage's write history into its successor's seed, or name the discard"]
#[derive(Clone, Copy, Debug)]
pub(crate) struct WriteHistory(bool);

impl WriteHistory {
    /// No unbatched write behind — a fresh statement's chain, and a
    /// nested body's own walk (a batched subquery inside any body is
    /// another rule's: the nested rejection, the expression-body write
    /// refusal, the FOREACH CALL refusal).
    pub(crate) fn empty() -> Self {
        Self(false)
    }

    /// The fold both chain drivers run: the incoming history, then the
    /// other side's answer.
    pub(crate) fn union(self, other: Self) -> Self {
        Self(self.0 || other.0)
    }

    /// The history after one more clause validates: this clause's
    /// unbatched write, if any, joins for every later clause's
    /// batched-subquery check.
    pub(crate) fn after(
        self,
        clause: &Clause,
        is_write_procedure: &mut impl FnMut(&str) -> bool,
    ) -> Self {
        Self(self.0 || clause_is_unbatched_write(clause, is_write_procedure))
    }

    /// Whether an unbatched write precedes — the one read the
    /// batched-subquery composition rule makes.
    pub(crate) fn unbatched_write_behind(self) -> bool {
        self.0
    }
}

/// One clause's position in the validation walk that checks it: the
/// part's clauses, the clause's index among them, and the 42I25 write
/// history accumulated to that point. The one value the position-reading
/// checks take — the `CALL { … }` subquery checker (its 42I25 rule and
/// `IN TRANSACTIONS` modifier battery) and the `USE` placement rule — so
/// position and history travel together and no checker re-derives the
/// other's half.
#[derive(Clone, Copy)]
pub(crate) struct ClausePosition<'a> {
    pub(crate) clauses: &'a [Clause],
    pub(crate) index: usize,
    pub(crate) write_history: WriteHistory,
}

impl ClausePosition<'_> {
    /// Whether this clause is its part's last *substantive* clause: no
    /// non-routing clause follows it (trailing routing `USE`s do not
    /// count) — the one terminality fact, consumed by the `RETURN`/
    /// `FINISH` terminal check and the `REPORT STATUS` terminality rule
    /// alike, so the two never disagree on a part's shape.
    pub(crate) fn is_terminal(&self) -> bool {
        self.clauses[self.index + 1..]
            .iter()
            .all(crate::clause_kind::clause_is_routing)
    }

    /// Whether this clause is its part's only substantive clause (routing
    /// `USE`s do not count) — the part shape the IR `YIELD *` backstop
    /// reads.
    pub(crate) fn is_lone_substantive(&self) -> bool {
        crate::clause_kind::query_clause_count(self.clauses) == 1
    }
}
