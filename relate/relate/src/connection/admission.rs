//! Statement admission (ADR-0248, ADR-0259; the plan-cache stages and
//! the `Admission` bundle they produce, ADR-0503): the one admission
//! sequence every statement path enters — health and failed-transaction
//! gates, the plan-cache lookup stages, the parse-and-plan tail, the
//! admission gates — extracted from `dispatch.rs` so that module keeps
//! the reservation → dispatch epilogue its own doc describes and this
//! one owns everything before it. The cache itself lives in `cache.rs`,
//! the EXPLAIN/PROFILE render in `render.rs`.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use web_time::Instant;

use relate_front::parse_and_lower_statement_with_policy_and_params;
use relate_front::validate::StatementPolicy;
use relate_parser::PreambleMode;
use relate_planner::{
    is_database_admin_command, plan_contains_dynamic_operands, plan_has_bound_value_dependent_site,
    QueryType,
};

use super::cache::{CacheHit, CacheUse, InsertSeed, Lookup};
use super::reservation::PlanOrigin;
use super::Connection;
use crate::gate::ResultStamp;
use crate::plan_bytes::plan_bytes;
use crate::plan_cache::{HitPayload, MAX_CACHED_STATEMENT_BYTES};
use crate::{Result, Value};

/// What [`Connection::admit_statement`] resolves: the parsed preamble
/// mode plus the gated, classified logical plan — one bundle so
/// `run_query` and `explain_plan` share the single admission sequence —
/// the always-on PARSE / PLAN stage durations of the admission
/// (LABS-832), the first two arms of the phase split, and the statement's
/// clock: `started` (ADR-0221, one measurement around the whole
/// statement) and the commit-timing policy's opt-in flag, both read at
/// the top of the one admission sequence so every statement path — the
/// worker body and the ADR-0504 fast path — stamps identical timing.
/// The third arm — EXECUTE — is measured by the statement's dispatch (or
/// the EXPLAIN render), and the complete split is constructed only at the
/// stamping tail, where the result header takes it.
pub(super) struct Admission {
    pub(super) facts: AdmittedFacts,
    /// Where this plan came from and how its bytes are charged against the
    /// workspace pool.
    pub(super) origin: PlanOrigin,
}

/// The immutable execution facts of an admitted statement, borrowed by
/// dispatch and rendering without destructuring and reassembling fields.
pub(super) struct AdmittedFacts {
    /// ADR-0221: one measurement around the whole statement body —
    /// parse, plan, gates, dispatch — stamped onto every result.
    pub(super) started: Instant,
    /// The commit-timing policy's opt-in flag (the write path derives
    /// its parse instant from `started` under this flag; LABS-832's
    /// always-on split lives in the `parse`/`plan` durations instead).
    /// Carrying the flag rather than a second instant holds the
    /// invariant `t_parse == started` by construction.
    pub(super) timing_on: bool,
    /// The statement preamble. `EXPLAIN` and `PROFILE` are mutually
    /// exclusive — the parser rejects a second one — so the admission
    /// carries one mode. Either non-execute mode renders instead of
    /// inserting a cache entry, and a hit is always [`PreambleMode::Execute`].
    pub(super) preamble: PreambleMode,
    /// The plan-derived administration fact, resolved once at admission
    /// (ADR-0116 §2): the EXPLAIN arm, the PROFILE epilogue, the dispatch
    /// target selection and the notification view all read this one value
    /// instead of re-deriving it from the plan.
    pub(super) admin: bool,
    /// The admitted plan paired with its coherence stamps (ADR-0503).
    pub(super) plan: crate::plan_coherence::AdmittedPlan,
    pub(super) stamp: ResultStamp,
    /// The admission's measured timing facts (LABS-832 + LABS-1120) as the
    /// one carrier — the PARSE / PLAN durations, the fine sub-split and
    /// the plan-cache outcome — never loose same-typed fields beside it,
    /// so the facts cannot drift between shapes on the way to the
    /// stamping tail.
    pub(super) timing: crate::phase_timing::AdmissionTiming,
    /// ADR-0503: the hit path's already-merged effective parameter map —
    /// the caller's own plus the extracted `$__AUTO_*__` values, merged
    /// once where the gates ran under it, so every consumer after
    /// admission sees the values exactly as a hand-written parameterized
    /// statement would and the caller merges nothing. `None` on every
    /// other path: the caller's undisturbed map IS the effective one.
    pub(super) effective: Option<BTreeMap<String, Value>>,
    /// The statement's authored spellings (ADR-0718), one per extracted
    /// literal, empty on every original-text compile (such a plan never
    /// carries a placeholder — the reserved-prefix caller check excludes
    /// the one spelling that could, and an empty list substitutes
    /// nothing, so no `None` variant is needed). Shared from the cache
    /// channel that already carried the values.
    pub(super) spellings: Arc<relate_parser::AuthoredSpellings>,
}

impl AdmittedFacts {
    /// The one `AdmittedFacts` construction (ADR-0503): derives `admin` once
    /// from `plan.logical` (ADR-0116 §2) so both admission paths — cache hits
    /// and the uncached tail — share one spelling and cannot drift.
    fn stage(
        clocks: AdmitClocks,
        preamble: PreambleMode,
        plan: crate::plan_coherence::AdmittedPlan,
        stamp: ResultStamp,
        timing: crate::phase_timing::AdmissionTiming,
        effective: Option<BTreeMap<String, Value>>,
        spellings: Arc<relate_parser::AuthoredSpellings>,
    ) -> Self {
        let admin = is_database_admin_command(&plan.logical);
        Self {
            started: clocks.started,
            timing_on: clocks.timing_on,
            preamble,
            admin,
            plan,
            stamp,
            timing,
            effective,
            spellings,
        }
    }

    /// Effective parameter map for this statement: the merged auto-parameter
    /// map when present, otherwise the caller's undisturbed map.
    pub(super) fn params<'a>(
        &'a self,
        caller: &'a BTreeMap<String, Value>,
    ) -> &'a BTreeMap<String, Value> {
        self.effective.as_ref().unwrap_or(caller)
    }
}

impl Connection {
    /// The one statement-admission sequence (ADR-0259): the health gate,
    /// the failed-transaction gate, parse + front-end lowering, then the
    /// plan gates and classification — and the statement's clock, armed
    /// at the top so `started` covers every stage below (ADR-0221).
    /// `run_query` and `explain_plan`'s worker body both enter here — one
    /// canonical entry, so no statement path can skip a gate. Errors
    /// surface through the caller's usual epilogue (the transaction fails
    /// there).
    pub(super) fn admit_statement(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
    ) -> Result<Admission> {
        match self.admit_prefix(cypher, params, cache, started)? {
            Prefix::Hit(admission) => Ok(admission),
            Prefix::Cold {
                preview,
                tail,
                clocks,
            } => self.admit_uncached(cypher, params, preview, tail, clocks),
        }
    }

    /// [`Self::admit_statement`]'s non-recursive half (ADR-0663): the
    /// clock, health and failed-transaction gates, the preview read, and
    /// the cache lookup with the hit admission — every stage that cannot
    /// recurse with statement nesting (a hit carries no front, ADR-0651;
    /// the parse-bearing tail is what the query worker exists for, its
    /// nesting cap tuned for the worker's stack). Shared by
    /// [`Self::admit_statement`] and the cache-hit inline route's probe
    /// ([`Self::admit_hit_only`]), so no admission gate can run on one
    /// path and be missed on the other.
    fn admit_prefix(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        cache: CacheUse,
        started: Instant,
    ) -> Result<Prefix> {
        // The clock is the caller's input, armed before the first gate so
        // the ADR-0221 total covers admission itself: `started` for every
        // result. A caller retrying a statement passes the first
        // attempt's clock so the caller-visible total spans both attempts
        // (REL8-1120).
        // The commit-timing window opens with the statement; the flag is
        // the policy opt-in, and the write path derives the instant from
        // `started` under it — no second clock reading exists.
        let timing_on = self.inner.timing_on.load(Ordering::Relaxed);
        self.inner.check_healthy()?;
        // The failed-transaction gate: the one spelling of the refusal
        // (txn.rs), every statement path's own.
        if let Some(txn) = self.txn.as_ref() {
            txn.refuse_if_failed()?;
        }
        // ADR-0371: the store's RELATE_PREVIEW-resolved set threads
        // into the parse -- a gated preview construct (CIP-278 COMBINE)
        // fails closed with the authored disabled-feature error here,
        // before anything of it plans or executes. ADR-0378: the set has one
        // owner, the store-level `StoreServices` bundle, so admission reads
        // it from the graph under a read guard rather than keeping a second
        // copy on `Shared`.
        let preview = {
            let _read = self.inner.read_guard()?;
            self.inner.graph.preview()
        };
        // LABS-832: the PARSE phase — the cache lookup stages (ADR-0503),
        // then on everything but a hit the front-end parse and lowering,
        // measured always-on (the admission's own `timing_on` flag above
        // serves the separate commit-timing policy).
        let parse_started = Instant::now();
        // ADR-0503: the lookup decides only the uncached tail's seed —
        // every variant named, so a variant added later fails to compile
        // here instead of silently falling into a catch-all. A hit stages
        // its admission directly in [`Self::admit_hit`] and returns it; a
        // miss seeds the insert; a skip enters the tail with no seed. One
        // tail call serves the last two alike.
        let clocks = AdmitClocks {
            started,
            timing_on,
            parse_started,
        };
        let tail = match self.cache_lookup(cypher, params, cache, preview) {
            Lookup::Hit(hit) => {
                // The cache-hit inline route's containment rule
                // (ADR-0663), its one home: the planner's composer over
                // the entry's plan and carried AST. A probe hit that
                // fails any conjunct is the probe's cold — the worker's
                // full admission re-runs every stage and serves the hit
                // on its own stack. A probe hit that passes is the
                // inline route's own (the observable the route's tests
                // read); a query-mode hit below is the worker's and
                // counts nothing.
                if cache == CacheUse::RawProbe
                    && !relate_planner::hit_is_inline_safe(&hit.handles.plan, &hit.handles.query)
                {
                    return Ok(Prefix::Cold {
                        preview,
                        tail: UncachedTail::Bypassed,
                        clocks,
                    });
                }
                match self.admit_hit(cypher, params, hit, clocks)? {
                    Some(admission) => {
                        // A probe hit that passed the rule AND admitted
                        // is the inline route's own — the observable the
                        // route's tests read. A query-mode hit is the
                        // worker's and counts nothing; a literal-shape
                        // rejection below never ran inline and counts
                        // nothing either.
                        #[cfg(all(test, not(target_arch = "wasm32")))]
                        if cache == CacheUse::RawProbe {
                            self.hit_inline_statements += 1;
                        }
                        return Ok(Prefix::Hit(admission));
                    }
                    None => UncachedTail::RejectedHit,
                }
            }
            Lookup::Miss(seed) => UncachedTail::SeededMiss(seed),
            Lookup::Skip => UncachedTail::Bypassed,
        };
        Ok(Prefix::Cold {
            preview,
            tail,
            clocks,
        })
    }

    /// The cache-hit inline route's probe (ADR-0663): the admission
    /// prefix with the probe's cache mode — stage 1 of the lookup only,
    /// never the normalizing stage 2, whose recursion belongs to the
    /// query worker's stack — answering only a raw hit the prefix's
    /// containment check admitted. Everything cold or declined returns
    /// `None` and stays the query worker's, its parse recursion the
    /// thing the worker's 64 MiB stack exists for. The prefix is the
    /// one shared spelling: no admission stage can run on one path and
    /// be missed on the other.
    pub(super) fn admit_hit_only(
        &mut self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        started: Instant,
    ) -> Result<Option<Admission>> {
        match self.admit_prefix(cypher, params, CacheUse::RawProbe, started)? {
            Prefix::Hit(admission) => Ok(Some(admission)),
            // A `Cold` here is every declined outcome alike — a raw
            // miss, a bypass, a reserved-prefix caller map, a hit the
            // containment rule refused, or a hit rejected for
            // literal-shape safety — and the probe drops the tail: the
            // worker's own admission re-runs every stage and reports
            // whatever the uncached run reports.
            Prefix::Cold { .. } => Ok(None),
        }
    }

    /// The cache-hit admission path (ADR-0503 stage 3): the entry's
    /// handles ride out of the lookup, so an eviction after it cannot
    /// fail the hit (the Arcs keep the plan valid; freshness is the
    /// footprint, epoch and grade checks under the guard), and the caller
    /// receives the already-merged effective map (it merges nothing). The
    /// lookup was the whole PARSE window, so the fine sub-split stamps the
    /// true zero and the outcome explains it; the hit verification below
    /// (the value-dependent class set, [`plan_has_bound_value_dependent_site`])
    /// runs inside the PLAN window —
    /// armed before it, closed after — so its cost stays measured in the
    /// coarse `plan` duration, never hidden from the envelope.
    fn admit_hit(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        hit: HitPayload,
        clocks: AdmitClocks,
    ) -> Result<Option<Admission>> {
        let parse = clocks.parse_started.elapsed();
        // LABS-832: the PLAN phase — the freshness admission (footprint,
        // epoch and grade), a possible replan from the carried AST, the
        // hit verification, and the admission gates.
        let plan_started = Instant::now();
        // The spellings stay the hit payload's own Arc — handed to the
        // admission below, never echoed through the CacheHit (the caller
        // already owned what the echo would return).
        let spellings = Arc::clone(&hit.spellings);
        let CacheHit {
            plan,
            stamp,
            effective,
            outcome,
            template,
        } = self.admit_from_cache(
            cypher,
            hit.handles,
            hit.stage,
            &hit.values,
            &spellings,
            params,
        )?;
        // A shared plan was compiled for one literal value. The five
        // value-dependent classes that survive to a hit each have exactly
        // one owner — the bound float/integer site and the UNWIND/FOR
        // element binding (REL8-2618), the typed-builtin argument a
        // parameter or a value-pinned alias feeds (REL8-2835), and the
        // subscript over a value-decided list (ADR-0789), are vetoed
        // here by the one targeted check below, and the bound-list
        // type-analysis class is tripped by dispatch's optimistic-hit
        // retry — while every other class the front could reject on
        // values is closed before this point.
        // ADR-0651 §Decision is the one ledger: it names every class and
        // its owner (the insert gate, the typed auto-parameter names, the
        // constructor guard, the normalizer's depth cap and the payload
        // boundary's guard close the rest).
        let literal_rejected = plan_has_bound_value_dependent_site(&plan.logical, &effective);
        if literal_rejected {
            // LABS-1120: the hit was rejected for literal-shape safety —
            // the statement runs an original compile, so no cached plan
            // served it: the outcome reports the miss that the run was.
            // (The rejection itself never reaches a result: a statement
            // whose literals fail the shape rules fails its own original
            // compile too, and an admission failure carries no result
            // header.) `None` is the rejection; the tail decision is the
            // caller's — it owns every uncached tail alike.
            return Ok(None);
        }
        Ok(Some(Admission {
            facts: AdmittedFacts::stage(
                clocks,
                PreambleMode::Execute,
                plan,
                stamp,
                crate::phase_timing::AdmissionTiming {
                    parse,
                    plan: plan_started.elapsed(),
                    stages: relate_front::ParseStages::ZERO,
                    plan_cache: outcome,
                },
                Some(effective),
                spellings,
            ),
            origin: PlanOrigin::Hit { template },
        }))
    }

    /// The uncached admission tail (ADR-0259's parse-and-plan stages, with
    /// ADR-0503's parameterized compile): a seed-bearing miss compiles the
    /// rewritten statement once and, when that plan is eligible, that is
    /// the plan that runs. The cache insert itself waits until the
    /// statement has reserved workspace. Anything that does not
    /// participate — or whose rewritten compile fails — compiles the
    /// original text once.
    fn admit_uncached(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        preview: relate_core::PreviewFeatures,
        tail: UncachedTail,
        clocks: AdmitClocks,
    ) -> Result<Admission> {
        let cache = tail.outcome();
        let policy = StatementPolicy {
            safe_mode: self.inner.resolved.safe_mode,
            max_traversal_depth: self.inner.resolved.max_traversal_depth,
        };
        if let UncachedTail::SeededMiss(seed) = tail {
            if let Some(admission) =
                self.seeded_admission(cypher, preview, policy, params, seed, clocks)?
            {
                return Ok(admission);
            }
        }
        // ADR-0699: the guarded front-end parse — the store predicate is
        // the helper's, so a store-registered procedure is never shadowed
        // by a compat-callables table entry.
        let parsed = self.parse_with_store_predicate(cypher, preview, policy, params)?;
        let parse = clocks.parse_started.elapsed();
        let mode = parsed.preamble;
        // LABS-832: the PLAN phase — binding, logical planning and the
        // admission classification, measured always-on.
        let plan_started = Instant::now();
        let (admitted_plan, stamp) = self.plan_gate_classify(parsed.query, params)?;
        let plan_dur = plan_started.elapsed();
        let bytes = plan_bytes(&admitted_plan.logical);
        Ok(Admission {
            facts: AdmittedFacts::stage(
                clocks,
                mode,
                admitted_plan,
                stamp,
                crate::phase_timing::AdmissionTiming {
                    parse,
                    plan: plan_dur,
                    stages: parsed.stages,
                    plan_cache: cache,
                },
                None,
                Arc::new(Vec::new()),
            ),
            origin: PlanOrigin::Statement(bytes),
        })
    }

    fn seeded_admission(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        policy: StatementPolicy,
        params: &BTreeMap<String, Value>,
        seed: InsertSeed,
        clocks: AdmitClocks,
    ) -> Result<Option<Admission>> {
        let Some(compiled) = self.compile_parameterized(
            cypher,
            preview,
            policy,
            params,
            seed,
            clocks.parse_started,
        )?
        else {
            return Ok(None);
        };
        let plan_depends_on_params = compiled.plan_depends_on_params;
        let seed_spellings = Arc::clone(&compiled.pending.spellings);
        let admission = Admission {
            facts: AdmittedFacts::stage(
                clocks,
                compiled.preamble,
                compiled.plan,
                compiled.stamp,
                crate::phase_timing::AdmissionTiming {
                    parse: compiled.parse,
                    plan: compiled.plan_dur,
                    stages: compiled.stages,
                    plan_cache: crate::PlanCacheOutcome::Miss,
                },
                Some(compiled.effective),
                seed_spellings,
            ),
            origin: PlanOrigin::Cacheable(Box::new(compiled.pending)),
        };
        Ok(cache_insert_eligible(&admission, cypher, plan_depends_on_params).then_some(admission))
    }

    /// ADR-0699: the one front-end parse with the store predicate, shared
    /// by the uncached admission tail and the plan-cache compile, so a
    /// procedure the store registered (ADR-0116 §10) is never shadowed by
    /// a compat-callables table entry and neither site re-derives the
    /// pairing by hand. The publication read guard covers the cheap
    /// per-entry registry probe only — never the parse itself (the
    /// tokenize/parse stage runs between lock sections), so commit
    /// publication, follow reload and checkpoint writes are not blocked
    /// by a statement's parse. A registration racing the snapshot takes
    /// effect at the next statement's parse. Each caller keeps its own
    /// error policy around the call (`?` in the admission tail, the
    /// swallow-to-uncached `let … else` in the cache compile).
    pub(super) fn parse_with_store_predicate(
        &self,
        cypher: &str,
        preview: relate_core::PreviewFeatures,
        policy: StatementPolicy,
        params: &BTreeMap<String, Value>,
    ) -> Result<relate_front::LoweredStatement> {
        let snapshot = {
            let _read = self.inner.read_guard()?;
            // The guard-held facade exposes the registry probe directly
            // (GraphCell -> LiveQuery -> the engine -> Graph), so the
            // helper reads it without the explicit `graph()` accessor.
            relate_front::compat_callables::registration_snapshot(&|name| {
                self.inner.graph.has_procedure(name)
            })
        };
        parse_and_lower_statement_with_policy_and_params(cypher, preview, policy, params, &|name| {
            relate_front::compat_callables::registered_in(name, snapshot)
        })
    }
}

/// The clock facts `admit_statement` arms before its first gate, bundled
/// so they thread to the uncached tail and the one construction as one
/// named carrier — the connection module's convention for stage
/// hand-offs (`DispatchCtx`, `TxnRun`) — instead of loose same-typed
/// positionals whose swap would compile (found in review).
#[derive(Clone, Copy)]
struct AdmitClocks {
    started: Instant,
    timing_on: bool,
    /// The PARSE window's own clock (ADR-0491's coarse split): opened at
    /// `admit_statement`'s entry, closed where the front's parse ran —
    /// riding the bundle so no admission seam carries a bare `Instant`
    /// beside it (REL8-1946).
    parse_started: Instant,
}

/// The admission prefix's resolution (ADR-0663): a hit that admitted —
/// the statement can run now, nothing recursive ran and none will — or
/// the cold tail with the facts [`Connection::admit_uncached`] needs.
/// Modelled as exactly the reachable states, the `UncachedTail`
/// convention: a nullable `Admission` beside a tail would compile but
/// cannot occur (a hit never reaches the tail).
enum Prefix {
    Hit(Admission),
    Cold {
        preview: relate_core::PreviewFeatures,
        tail: UncachedTail,
        clocks: AdmitClocks,
    },
}

/// The cache lookup's resolution for the uncached tail (LABS-1120),
/// modelled as exactly the reachable states — never a nullable pair, in
/// which a seed beside a non-`Miss` outcome would compile but cannot
/// occur: only a seed-bearing miss carries a seed; a hit rejected for
/// literal-shape safety and a bypass both compile the original text with
/// no insert.
enum UncachedTail {
    /// A seed-bearing miss (ADR-0503 stage 2): the tail compiles the
    /// rewritten statement, and when eligible that plan runs and inserts.
    SeededMiss(InsertSeed),
    /// A hit rejected for literal-shape safety: the original text
    /// compiles, nothing inserts — no cached plan served, so the outcome
    /// is `miss`.
    RejectedHit,
    /// The cache was not consulted (the plan-tree bypass, a caller
    /// parameter map carrying the reserved prefix, a non-cacheable
    /// statement): the original text compiles, nothing inserts.
    Bypassed,
}

impl UncachedTail {
    /// The plan-cache outcome the tail stamps.
    fn outcome(&self) -> crate::PlanCacheOutcome {
        match self {
            Self::SeededMiss(_) | Self::RejectedHit => crate::PlanCacheOutcome::Miss,
            Self::Bypassed => crate::PlanCacheOutcome::Bypassed,
        }
    }
}

/// ADR-0503's insert eligibility, read from the finished admission — the
/// one predicate that owns every exclusion, so "what gets cached?" has
/// one home: no `EXPLAIN`/`PROFILE` preamble, the statement text within
/// [`MAX_CACHED_STATEMENT_BYTES`] (the memory bound), a read-classified
/// statement (`r`, and not write-routed — an ontology write procedure can
/// classify `r`). The session's conservative exclusions (research note §7)
/// ride the classification itself: the planner folds a writing
/// `CALL { … }` body, a `CALL { … } IN TRANSACTIONS` (ADR-0820) and a
/// `FOREACH` as writes, so none can classify `r` — the exclusion is
/// enforced where it is owned, never re-encoded here.
/// Writes never insert; a write's commit advances the generation and stamps
/// the tokens it changed, so a reader whose footprint reads one re-decides
/// at that stamp, not every reader re-planning. One more exclusion, found
/// in review: a plan carrying a **dynamic name operand** (dynamic label or
/// property key) never inserts — the front validates such operands against
/// bound *values* at lowering time (LABS-709, with a content half an empty
/// or null-byte name beyond its type half), and a hit skips lowering, so
/// caching it would let a later statement's values escape that admission
/// check. Such statements stay uncached, never silently unvalidated. A plan
/// that read a variable-length hop bound from a bound parameter
/// (ADR-0869) never inserts either: the bound is folded into the plan.
pub(super) fn cache_insert_eligible(
    admission: &Admission,
    cypher: &str,
    plan_depends_on_params: bool,
) -> bool {
    admission.facts.preamble == PreambleMode::Execute
        && cypher.len() <= MAX_CACHED_STATEMENT_BYTES
        && admission.facts.stamp.qtype == QueryType::Read
        && !admission.facts.stamp.write_route
        && !plan_contains_dynamic_operands(&admission.facts.plan.logical)
        && !plan_depends_on_params
}
