//! The `NEXT`-chain validation driver: the seed one chain validates
//! from ([`StageSeed`], its named constructors the only ways to build
//! one), the stage driver, and the whole-chain walk both the planner's
//! entry and a `CALL { … }` body reach it through. Split from the
//! clause-validation walk so the chain policy has one home.

use relate_core::{Error, Result};
use relate_ir::{Clause, Query};

use crate::binding::{next_stage_scope, Env};

use super::subquery::validate_stage_star_rule;
use super::write::WriteHistory;
use super::Scope;

/// The conclude rule's CE text — one spelling for both of the rule's
/// halves (the per-part feeding check, the concluding-subquery check),
/// so a correction can never leave one arm behind.
const CONCLUDE_REFUSAL: &str =
    "InvalidClauseComposition: query must conclude with RETURN, FINISH, an update, or a unit subquery";

/// Whether the conclude rule's subquery arm (REL8-2594) judges the
/// conclusion of the chain a [`validate_query_with_env`] walk validates
/// — stated once by each entry, never re-derived mid-chain:
///
/// - [`ConcludingScope::Judged`] — a planned statement's chain (its
///   final clause is the query's own conclusion; live Neo4j refuses
///   "Query cannot conclude with CALL … a unit subquery call …") and a
///   `WHEN`/`ELSE` arm body's (its return/update discipline, the
///   arm-class round's live probes);
/// - [`ConcludingScope::Body`] — a `CALL { … }` body's chain:
///   upstream's acceptance corpus pins the opposite there — an
///   exporting call ending a body, and ending a `UNION` arm another
///   arm's `RETURN` follows — so the arm stands down for the body's
///   whole chain.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConcludingScope {
    Judged,
    Body,
}

/// The seed one whole `NEXT` chain (a planned statement, or a `CALL { … }`
/// body's own chain) validates from — the one spelling of it, shared by
/// the planner's entry ([`crate::plan::plan_checked`]) and the validate
/// layer's chain walk, so the chain facts have no second form:
///
/// - `env` is what the chain's first stage may bind, `names` the order its
///   `RETURN *` expands them in;
/// - `excluded_imports` is the scope-clause star exclusion — empty for a
///   planned statement, a scope clause's declared imports for a `CALL`
///   body (threaded unchanged into every later stage);
/// - `scope_clause` is the scope-clause fact itself —
///   `CallScope::has_scope_clause()`'s answer, carried once here instead
///   of re-derived from the exclusion set's emptiness (a planned
///   statement is not a scope-clause body);
/// - `write_history` is the 42I25 fact behind the chain's first stage:
///   empty for a fresh statement and for a body (a subquery body's chain
///   starts fresh; an `IN TRANSACTIONS` subquery inside any body is the
///   nested rejection's, never that rule's);
/// - `imports` is the chain's aggregation-import set, fixed at the seed
///   and threaded unchanged through every later stage (empty for a
///   planned statement, a body's declared or whole-row imports).
///
///
/// Every seed is built by a named constructor — the boundary convention
/// the sibling `Scope` states — so no call site pairs the facts wrong:
/// [`Self::statement`] (the planner's entry), [`Self::body`] (a `CALL`
/// body, deriving the scope-clause fact from the scope itself), and
/// [`Self::successor`] (the one chain-advance policy).
pub(crate) struct StageSeed {
    pub(crate) env: Env,
    pub(crate) names: Vec<String>,
    pub(crate) excluded_imports: std::collections::HashSet<String>,
    pub(crate) scope_clause: bool,
    pub(crate) write_history: WriteHistory,
    /// The chain's own aggregation-import set ([`super::Scope::imports`]):
    /// fixed once at the chain's seed and threaded unchanged through
    /// every later stage — empty for a planned statement, a `CALL { … }`
    /// body's declared (or whole-row) imports for a body. Never
    /// re-derived from a later stage's `env`: a `NEXT` stage's seed
    /// bindings already include the previous stage's exported columns
    /// (REL8-2585), which are ordinary non-grouping variables, not
    /// imports.
    imports: crate::agg::Imports,
}

impl StageSeed {
    /// A fresh statement's seed: nothing inherited, nothing excluded, no
    /// write behind — the planner's entry, and nothing else.
    pub(crate) fn statement() -> Self {
        Self {
            env: Env::new(),
            names: Vec::new(),
            excluded_imports: crate::names::no_excluded_imports(),
            scope_clause: false,
            write_history: WriteHistory::empty(),
            imports: crate::agg::Imports::new(),
        }
    }

    /// A `CALL { … }` body's seed: the body's incoming scope (`env`), its
    /// own `RETURN *` expansion order (`names`), and the scope clause's
    /// import exclusion — with the scope-clause fact derived from the
    /// scope itself, the one statement of it. No write history behind: a
    /// body's chain starts fresh. `env`'s own keys are the body's
    /// aggregation imports (ADR-0453: every declared import, or the
    /// whole row for a naked body) — captured once, here, so a later
    /// `NEXT` stage of the body keeps exactly this set
    /// ([`Self::successor`]) rather than one re-derived from its own
    /// larger seed.
    pub(crate) fn body(
        scope: &relate_ir::CallScope,
        env: Env,
        names: Vec<String>,
        excluded_imports: std::collections::HashSet<String>,
    ) -> Self {
        let imports = env.keys().cloned().collect();
        Self {
            env,
            names,
            excluded_imports,
            scope_clause: scope.has_scope_clause(),
            write_history: WriteHistory::empty(),
            imports,
        }
    }

    /// A `WHEN`/`ELSE` arm body's seed: the arm shares the enclosing
    /// scope wholesale — its chain starts fresh (no write behind), its
    /// own `RETURN *` expansion order is the same empty-seed derivation
    /// the arm's output names always used, no import exclusion, no scope
    /// clause, and nothing an aggregation import
    /// ([`Self::statement`]'s empty `imports`, which this seed keeps):
    /// the branch shares the enclosing scope's bindings but is a fresh
    /// stage, never one of the enclosing scope's own imports.
    pub(crate) fn branch(env: Env) -> Self {
        Self {
            env,
            ..Self::statement()
        }
    }

    /// The seed the `NEXT` stage validates from — the one chain-advance
    /// policy: the previous stage's exported columns plus this seed's
    /// inherited names (the chained statement keeps the imported names
    /// visible in *every* of its parts), the same exclusion set and
    /// scope-clause fact, and `write_behind` — the previous stage's 42I25
    /// answer. `imports` carries over unchanged (REL8-2585): a `NEXT`
    /// stage's own exported columns join `env`/`names` to stay visible,
    /// but they are ordinary non-grouping variables, never aggregation
    /// imports — only the chain's original import set (empty for a
    /// statement, a `CALL` body's declared or whole-row imports) stays
    /// exempt from the grouping-key discipline in every later stage.
    pub(crate) fn successor(self, output_names: &[String], write_behind: WriteHistory) -> Self {
        let (env, names) = next_stage_scope(&self.env, &self.names, output_names);
        Self {
            env,
            names,
            write_history: write_behind,
            ..self
        }
    }

    /// The per-part scope this seed's `env`/`imports` build — the one
    /// pairing of the two facts the seed owns, so a later field added
    /// beside them has one call site to update, not every consumer.
    pub(crate) fn stage_scope(&self) -> Scope {
        Scope::stage(self.env.clone(), self.imports.clone())
    }
}

/// What one validated stage hands its `NEXT` successor: the columns it
/// exports, and the 42I25 write history behind it — the seed's incoming
/// fact folded with this stage's own unbatched writes.
struct StageValidation {
    output_names: Vec<String>,
    write_behind: WriteHistory,
}

/// The nested-body entry: a body's own walk starts with no 42I25 history
/// (a batched subquery inside any body is another rule's — the nested
/// rejection, the expression-body write refusal, the FOREACH CALL
/// refusal), and its answer is this rule's business never — discarded
/// here, by name.
pub(crate) fn validate_nested_body(
    clauses: &[Clause],
    scope: Scope,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<()> {
    let _ = super::validate_clauses_with_env(
        clauses,
        scope,
        WriteHistory::empty(),
        is_write_procedure,
    )?;
    Ok(())
}

/// The stage-level validation driver: the structural composition rules one
/// planned stage must satisfy, its per-part semantic checks, and its output
/// columns (the UNION column-agreement check).
/// [`validate_query_with_env`] runs it once per stage of a chain — the
/// planner's entry ([`crate::plan::plan_checked`]) and a `CALL { … }`
/// body's walk both reach it through that driver, never directly.
///
/// Returns the [`StageValidation`] the stage hands its `NEXT` successor:
/// its output columns, and the 42I25 write history behind it — the
/// seed's incoming fact folded with this stage's own unbatched writes.
/// The stage's parts are parallel `UNION` arms — each validates from the
/// same incoming fact, and their answers fold into the successor's.
fn validate_stage_with_env(
    query: &Query,
    seed: &StageSeed,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
) -> Result<StageValidation> {
    // No empty-`parts` arm: a `Query` invariantly carries at least one
    // part (the IR's own invariant — the shared body-descent skeleton's
    // `assert` states it, ADR-0740), so the walk below reads `query.parts`
    // unconditionally; a part with no clauses at all is the clause walk's
    // own 42N45 refusal, one spelling for the whole family.
    if !query.union_all.is_empty() {
        super::check_union_joiners(&query.union_all)?;
        if let Some(offender) = query
            .parts
            .iter()
            .flat_map(|p| p.clauses.iter())
            .find(|c| crate::clause_kind::clause_cannot_join_union(c))
        {
            return Err(Error::syntax(format!(
                "InvalidClauseComposition: {} cannot be used with UNION",
                crate::clause_kind::ir_clause_keyword(offender)
            )));
        }
    }
    // The successor's write history folds from the parts' answers alone:
    // each already carries the seed's incoming history (the one spelling
    // of the fact entering the fold).
    let mut write_behind = WriteHistory::empty();
    for part in &query.parts {
        write_behind = write_behind.union(super::validate_clauses_with_env(
            &part.clauses,
            seed.stage_scope(),
            seed.write_history,
            is_write_procedure,
        )?);
        // The conclude rule's clause-shaped half: a feeding clause
        // (`clause_feeds_stream`) cannot end a part wherever the part
        // sits. The rule's subquery arm is NOT this check's — it is the
        // chain driver's, scoped to the conclusions live Neo4j judges.
        if part
            .clauses
            .last()
            .is_some_and(crate::clause_kind::clause_feeds_stream)
        {
            return Err(Error::syntax(CONCLUDE_REFUSAL));
        }
    }
    // This stage's output columns, computed from the unrewritten parts. The
    // stage's own incoming scope seeds the computation: a bare `RETURN *`
    // stage projects exactly the variables passed through the previous
    // `NEXT`, so an empty seed here would drop them. The
    // exclusion set is the scope-clause import exclusion: a scope-clause
    // body's imports are in scope but a star must not re-expand them
    // (and every UNION arm must agree on that shape).
    let output_names = crate::names::parts_output_names(
        &query.parts,
        seed.names.to_vec(),
        &seed.excluded_imports,
    )?;
    Ok(StageValidation {
        output_names,
        write_behind,
    })
}

/// The whole-`NEXT`-chain validation driver: one stage through
/// [`validate_stage_with_env`], then the same walk over the stage's
/// successor with the seed its predecessor's answer derives — the one
/// seeding policy for a chain, shared by the planner's entry
/// ([`crate::plan::plan_checked`]) and by a `CALL { … }` body's own walk
/// (the caller that holds a query it will not plan, so validation never
/// re-enters the planner). `concluding` states, once per chain, whether
/// the conclude rule's subquery arm judges this chain's final clause
/// ([`ConcludingScope`]'s vocabulary). Returns the final stage's output
/// columns — the query's export set.
///
/// The seed's `names` and `excluded_imports` are different facts (the
/// struct's doc): `names` is what the body's own scope sees, so it is what
/// a body-level `RETURN *` expands (the whole outer scope for a naked
/// `CALL { … }`); `excluded_imports` is the scope-clause import exclusion
/// set (non-empty only for a scope clause, whose star must not re-expand
/// the imports). They coincide for a scope clause and differ for a naked
/// body. `call_body_names` derives both once; this walk threads them
/// through the chain, whose later stages still see the same imports.
pub(crate) fn validate_query_with_env(
    query: &Query,
    seed: StageSeed,
    is_write_procedure: &mut impl FnMut(&str) -> bool,
    concluding: ConcludingScope,
) -> Result<Vec<String>> {
    let StageValidation {
        output_names,
        write_behind,
    } = validate_stage_with_env(query, &seed, is_write_procedure)?;
    // The scope-clause star rule for this stage, folded into the one chain
    // walk: a scope-clause body's star arm must expand at least one name
    // the body itself introduces. The rule is the CALL-scope export
    // policy's (it lives in `subquery.rs`); this driver invokes it as its
    // per-stage hook, gated by the seed's carried scope-clause fact —
    // `CallScope::has_scope_clause()`'s answer, not a re-derivation from
    // the exclusion set's emptiness. Running it here (rather than in a
    // second recursion over the same chain) walks each stage once and
    // reuses the seed names this walk already carries.
    if seed.scope_clause {
        validate_stage_star_rule(query, &seed.names, &seed.excluded_imports)?;
    }
    match query.next.as_deref() {
        // The `NEXT` tail's terminal-alias rule, once per stage — the one
        // shared spelling, this site's text; the driver is where "a NEXT
        // follows" is known, so the rule never rides the per-arm fold
        // above.
        Some(next) => {
            super::refuse_unaliased_terminal_returns(
                query,
                "NoExpressionAlias: expression in RETURN followed by NEXT must use AS",
            )?;
            validate_query_with_env(
                next,
                seed.successor(&output_names, write_behind),
                is_write_procedure,
                concluding,
            )
        }
        // The conclude rule's subquery arm, at the chain's own final
        // stage (this driver is where that is known) and only where the
        // caller's [`ConcludingScope`] says the conclusion is judged.
        None => {
            if concluding == ConcludingScope::Judged {
                refuse_concluding_result_subquery(query)?;
            }
            Ok(output_names)
        }
    }
}

/// The conclude rule's subquery arm: the final stage's last part — the
/// query's own last clause — may not be a result-returning, unbatched
/// `CALL { … }` ([`clause_is_result_subquery`]'s one body-dependent
/// fact); a unit subquery call, a batched call, a procedure call and
/// every clause another clause follows stay legal, the feeding family
/// having been refused by the per-part check already.
fn refuse_concluding_result_subquery(query: &Query) -> Result<()> {
    let concluding = query.final_stage_concluding_clauses().last();
    if concluding.is_some_and(crate::clause_kind::clause_is_result_subquery) {
        return Err(Error::syntax(CONCLUDE_REFUSAL));
    }
    Ok(())
}
