//! The CALL-scope statement walkers: the scope-clause body walk (the
//! clause dispatch whose arms carry the undefined-variable, shadowing
//! and star-exclusion policies), its arm helpers (`apply_with_to_scope`,
//! `return_exports`, `apply_call_to_scope`), the NEXT-chain and
//! conditional-body recursion, the export walks that collect a body's
//! output names, the naked-CALL arm, and the top-level statement walk
//! that threads the one scope lifecycle — split from the module root
//! (the LABS-311 size gate) so the shared policy vocabulary and the
//! walkers stay one concern per file, with the file boundary following
//! the call graph: this file drives every walk, the module root holds
//! the policy helpers the arms read and the one lenient boundary.
//!
//! The walk is unconditionally strict — every check runs on every
//! query. The one lenient spelling is the module root's
//! [`call_subquery_exports`](super::call_subquery_exports) boundary,
//! which discards the errors of a walk whose query the strict
//! top-level pass has already rejected.

use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;
use relate_parser::{
    CallScope, CallSubqueryClause, Clause, ConditionalClause, ReturnClause, ReturnItem, Statement,
    WithClause,
};

use super::{
    advance_scope, bind_call_exports, bind_pattern_vars_checked, check_and_insert,
    check_and_insert_pattern_var, check_brace_return_items_aliased,
    check_call_return_items_aliased, check_return_references, check_with_references,
    conditional_bodies, reject_export_collision, reject_naked_call_shape, shadow_error,
};
use crate::ast::collect::{
    check_expr_vars_defined, check_names_allowed, clause_introduced_names, projected_names,
    search_score_var, union_chain,
};
use crate::ast::naming::{effective_name, item_variable};
use crate::ident_hash::{IdentBuildHasher, IdentHashSet};
use crate::output_vars::compute_subquery_output_vars;

/// The branch-seeding policy, the one spelling: a branch body's initial
/// scope is `imported ∪ carry` — the names an earlier NEXT stage declared
/// ride along as reference-visibility on top of the imported set (see
/// [`walk_branch_seeded`]'s doc for the CIP-213 semantics of `carry`).
fn branch_seed(
    imported: &IdentHashSet<SmallName>,
    carry: &IdentHashSet<SmallName>,
) -> IdentHashSet<SmallName> {
    // Pre-sized (ADR-0505 §4): the union of two known-length sets.
    let mut seed =
        IdentHashSet::with_capacity_and_hasher(imported.len() + carry.len(), IdentBuildHasher);
    seed.extend(imported.union(carry).cloned());
    seed
}

/// A row-source clause (`UNWIND <expr> AS a`, `LOAD CSV FROM <expr> AS
/// a`): its source expression reads only names already in scope, then
/// its alias is bound like any other body binding.
fn bind_row_source(
    source: &relate_parser::Expr,
    alias: &SmallName,
    imported: &IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    check_expr_vars_defined(source, local_scope)?;
    check_and_insert(alias, imported, local_scope)
}

/// Walks one branch (`clauses`; callers handle `.union` chains themselves)
/// of a scope-clause CALL subquery body, seeding `local_scope` from
/// `imported` (plus `carry` when the caller has one). Invokes `sink` for
/// every `Clause::Return`/`Clause::Finish` encountered with the exported
/// name set that clause produces, enforcing the undefined-variable
/// checks, shadowing, and the star-exclusion `NoVariablesInScope`
/// rejection throughout.
///
/// `carry` seeds extra reference-visible names beyond `imported` -- used
/// by CIP-213's NEXT-chain handling, where a later stage's clauses must
/// see whatever an earlier stage in the *same* body declared (its own
/// bound/projected names), without those carried names being treated as
/// "imported from the outer scope" for shadow-checking or
/// star-exclusion purposes -- only genuine `imported`
/// names get that treatment; `carry` is purely reference-visibility.
pub(super) fn walk_branch_seeded(
    clauses: &[Clause],
    imported: &IdentHashSet<SmallName>,
    carry: &IdentHashSet<SmallName>,
    sink: &mut dyn FnMut(IdentHashSet<SmallName>) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let mut local_scope: IdentHashSet<SmallName> = branch_seed(imported, carry);
    let mut excluded: IdentHashSet<SmallName> = imported.clone();

    for (index, clause) in clauses.iter().enumerate() {
        let last = index + 1 == clauses.len();
        match clause {
            Clause::Match(mc) => {
                bind_pattern_vars_checked(&mc.pattern, imported, &mut local_scope)?;
                if let Some(sv) = search_score_var(mc) {
                    check_and_insert_pattern_var(sv, imported, &mut local_scope)?;
                }
            }
            Clause::Merge(mc) => {
                bind_pattern_vars_checked(
                    std::slice::from_ref(&mc.pattern),
                    imported,
                    &mut local_scope,
                )?;
            }
            Clause::Create(cc) => {
                bind_pattern_vars_checked(&cc.pattern, imported, &mut local_scope)?;
            }
            Clause::Unwind(uw) => {
                bind_row_source(&uw.expr, &uw.alias, imported, &mut local_scope)?;
            }
            // A `LOAD CSV` row variable is a body binding like an
            // `UNWIND` alias: its source expression reads only names
            // already in scope, then its alias is bound like any other
            // body binding — a later clause of the same scope-clause
            // body reads it.
            Clause::LoadCSV(lc) => {
                bind_row_source(&lc.source, &lc.alias, imported, &mut local_scope)?;
            }
            Clause::Use(uc) => {
                check_expr_vars_defined(&uc.graph_expr, &local_scope)?;
            }
            // The row-producing catalog commands (e.g. a SHOW clause, a
            // fresh row source like MATCH with no prior clauses) put
            // their effective output columns — YIELD'd, or the full
            // catalog's under a bare `YIELD *` — into scope for a later
            // clause in this same scope-clause body to reference, e.g.
            // `CALL () { SHOW FUNCTIONS YIELD name ...
            // RETURN collect(name) }`: one guard, the same catalog
            // classification the other scope walkers use.
            c if crate::show_columns::is_catalog_clause(c) => {
                // The ordered column `Vec` (not the set-typed
                // `clause_introduced_names` fold) fixes the shadow-error
                // order; `catalog_output_names` is the one point the
                // engine-generated column text is classified.
                for v in crate::show_columns::catalog_output_names(c) {
                    check_and_insert(&v, imported, &mut local_scope)?;
                }
            }
            Clause::With(wc) => {
                apply_with_to_scope(wc, imported, &mut excluded, &mut local_scope)?;
            }
            Clause::CallSubquery(inner) => {
                apply_call_to_scope(inner, &excluded, &mut local_scope, last, &mut *sink)?;
            }
            Clause::Return(rc) => {
                let exported = return_exports(rc, &local_scope, &excluded)?;
                sink(exported)?;
            }
            Clause::Finish => {
                sink(IdentHashSet::default())?;
            }
            // CIP-135: [`walk_conditional_bodies`] owns the arm's policy
            // (including the sole-element invariant the grammar gives it).
            Clause::Conditional(cc) => {
                walk_conditional_bodies(cc, imported, carry, &mut *sink)?;
            }
            // Every other clause kind's introduced names ride the one
            // accumulation policy (`clause_introduced_names`) through the
            // shadow-checked insert — a procedure call's yields, and
            // every future binding kind — so this dispatch never
            // re-splits the canonical introduction fold (a row source
            // with an expression to check gets its own arm above).
            other => {
                for name in clause_introduced_names(other) {
                    check_and_insert(&name, imported, &mut local_scope)?;
                }
            }
        }
    }
    Ok(())
}

/// The alias policy a pass-through check runs under: star promotion
/// accepts bare pass-throughs only, the redeclaration check also accepts
/// the redundant self-alias — the module's subtlest invariant, named at
/// the type level so each call site states its own policy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AliasPolicy {
    /// `WITH a` — no alias.
    BareOnly,
    /// `WITH a` or the redundant self-alias `WITH a AS a`.
    AllowSelfAlias,
}

/// One WITH item's pass-through variable under `policy`: the item's
/// variable under its own output name when the item is a pass-through
/// the policy accepts, `None` otherwise. The variable test reads
/// [`item_variable`] — paren-transparent (LABS-1615/1616): a `WITH (a)`
/// item is the bare variable `a`, exactly like its unparenthesized
/// spelling.
fn pass_through_var(item: &ReturnItem, policy: AliasPolicy) -> Option<&SmallName> {
    let v = item_variable(item)?;
    match item.alias.as_ref() {
        None => Some(v),
        Some(a) if policy == AliasPolicy::AllowSelfAlias && a == v => Some(v),
        _ => None,
    }
}

/// The exportable scope: the body's scope minus the still-star-excluded
/// imported names — the one projection `return_exports`'s star bound and
/// a concluding CALL's trailing export share. Pre-sized (ADR-0505 §4):
/// the filter can only shrink the set, so the source length is an upper
/// bound.
fn star_visible(
    scope: &IdentHashSet<SmallName>,
    excluded: &IdentHashSet<SmallName>,
) -> IdentHashSet<SmallName> {
    let mut visible = IdentHashSet::with_capacity_and_hasher(scope.len(), IdentBuildHasher);
    visible.extend(
        scope
            .iter()
            .filter(|name| !excluded.contains(*name))
            .cloned(),
    );
    visible
}

/// The Return arm's export computation: the exported names (star
/// expansion minus the still-excluded names, plus every item's
/// effective name) and the strict star-with-empty-scope rejection.
fn return_exports(
    rc: &ReturnClause,
    local_scope: &IdentHashSet<SmallName>,
    excluded: &IdentHashSet<SmallName>,
) -> Result<IdentHashSet<SmallName>, EngineError> {
    check_return_references(rc, local_scope)?;
    // The star-visible bound is the incoming scope minus the still-
    // excluded names; the exported set is then the canonical
    // [`projected_names`] projection over that bound (a `*` passes the
    // bound through, every other item contributes its effective name).
    // The bound matters only for a `*` item, so a star-less RETURN
    // passes an empty bound and skips the filtered clone.
    let has_star = rc.items.iter().any(|i| i.all);
    let bound = if has_star {
        star_visible(local_scope, excluded)
    } else {
        IdentHashSet::default()
    };
    let exported = projected_names(&rc.items, &bound);
    if has_star && exported.is_empty() {
        return Err(EngineError::semantic(
            ErrorKind::NoVariablesInScope,
            "RETURN * is not allowed when there are no variables in scope",
        ));
    }
    Ok(exported)
}

/// The WITH arm's named policies, one sibling helper so the walker stays
/// a clause dispatch (LABS-518): the reference pre-check (every
/// referenced name visible), the imported-name-redeclaration check, the
/// star-exclusion promotion, and the always-referenceable scope rebuild
/// over [`projected_names`].
fn apply_with_to_scope(
    wc: &WithClause,
    imported: &IdentHashSet<SmallName>,
    excluded: &mut IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    // The WITH's own output names over the incoming scope: computed once,
    // read by the reference pre-check and the scope rebuild below.
    let projected = projected_names(&wc.items, local_scope);
    check_with_references(wc, local_scope, &projected)?;

    // A non-pass-through item whose output name equals an imported name
    // is a forbidden redeclaration — a bare `WITH a` or a redundant
    // self-alias `WITH a AS a` of an imported name is not one.
    for item in wc.items.iter().filter(|i| !i.all) {
        if let Some(name) = effective_name(item) {
            if imported.contains(&name)
                && pass_through_var(item, AliasPolicy::AllowSelfAlias).is_none()
            {
                return Err(name.with_str(shadow_error));
            }
        }
    }

    // Star promotion: only when this WITH consists *solely* of bare
    // pass-throughs of currently-excluded names do those names become
    // star-visible. The `Option<Vec>` collect is the totality test —
    // `None` already means some item is not a bare pass-through (a `*`
    // item classifies to `None`), so bundling with a `*`, a computed
    // expression or a fresh binding disqualifies promotion exactly as
    // the CIP-218 `WITH * , x` example requires.
    let promotions: Option<Vec<&SmallName>> = wc
        .items
        .iter()
        .map(|i| pass_through_var(i, AliasPolicy::BareOnly))
        .collect();
    if let Some(promotions) = promotions {
        if promotions.iter().all(|v| excluded.contains(v)) {
            for v in promotions {
                excluded.remove(v);
            }
        }
    }

    // The star projection is [`projected_names`] (a `*` item passes the
    // incoming local scope through, every other item contributes its
    // effective name) plus the import stickiness: the imported names
    // stay referenceable.
    let mut new_scope = projected;
    new_scope.extend(imported.iter().cloned()); // import stickiness
    *local_scope = new_scope;
    Ok(())
}

/// The CallSubquery arm's policy, one sibling helper beside
/// [`apply_with_to_scope`] so the walker stays a clause dispatch: the
/// nested call's exports plus its `REPORT STATUS AS` binding join the
/// body's scope, and a scoped body that *concludes* with a projecting
/// CALL exports the names in scope at that point, minus the still-hidden
/// imports (`CALL () { OPTIONAL CALL () { RETURN 1 AS data } }` exports
/// `data`).
fn apply_call_to_scope(
    inner: &CallSubqueryClause,
    excluded: &IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
    last: bool,
    sink: &mut dyn FnMut(IdentHashSet<SmallName>) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    check_call_return_items_aliased(&inner.statement)?;
    let exports = resolve_and_bind_call(inner, local_scope)?;
    if last && !exports.is_empty() {
        sink(star_visible(local_scope, excluded))?;
    }
    Ok(())
}

/// The one CALL-clause binding core both CallSubquery walks share: the
/// clause's exports (strictly resolved) plus its `REPORT STATUS AS`
/// binding join the enclosing scope, and the exports are handed back for
/// the caller's own policy (a concluding CALL's projection).
fn resolve_and_bind_call(
    csq: &CallSubqueryClause,
    scope: &mut IdentHashSet<SmallName>,
) -> Result<IdentHashSet<SmallName>, EngineError> {
    let exports = resolve_nested_call(csq, scope)?;
    bind_call_exports(scope, csq, exports.clone());
    Ok(exports)
}

/// Resolves and validates a (possibly nested) `CALL (...) { ... }`
/// clause, returning the set of names it exports back into the
/// enclosing scope. For a naked (`CallScope::None`) nested call, falls
/// back to the lenient `compute_subquery_output_vars` — a naked call
/// nested inside a scope-clause body adds no import semantics of its
/// own, and the top-level walk gives naked bodies their own full
/// recursion.
pub(super) fn resolve_nested_call(
    csq: &CallSubqueryClause,
    outer_scope: &IdentHashSet<SmallName>,
) -> Result<IdentHashSet<SmallName>, EngineError> {
    let imported = resolve_import_set(&csq.scope, outer_scope)?;
    match imported {
        None => Ok(compute_subquery_output_vars(&csq.statement).unwrap_or_default()),
        Some(imported) => branch_exports_with_union(&csq.statement, &imported, outer_scope),
    }
}

/// Resolves the import set a scope clause declares (`CALL (a, b) { … }`,
/// `CALL (*) { … }`): `Some` holds the names (which must all be
/// variables bound in the enclosing query immediately before this CALL),
/// `None` for a naked `CALL { ... }` (no new restrictions -- the legacy
/// importing-WITH behavior is unaffected by this module).
fn resolve_import_set(
    scope: &CallScope,
    outer_scope: &IdentHashSet<SmallName>,
) -> Result<Option<IdentHashSet<SmallName>>, EngineError> {
    match scope {
        CallScope::None => Ok(None),
        CallScope::Wildcard => Ok(Some(outer_scope.clone())),
        // Every imported name must exist in the outer scope (the canonical
        // fold; the reported offender is sorted-first, like every leaf).
        CallScope::Vars(names) => {
            // Pre-sized (ADR-0505 §4): the import list's length is the
            // exact final size.
            let mut imported: IdentHashSet<SmallName> =
                IdentHashSet::with_capacity_and_hasher(names.len(), IdentBuildHasher);
            imported.extend(names.iter().cloned());
            check_names_allowed(&imported, |n| outer_scope.contains(n))?;
            Ok(Some(imported))
        }
    }
}

/// Computes the union of every branch's (this statement plus its `UNION`
/// chain) exported names for a scope-clause body, enforcing that no
/// exported name may collide with `outer_scope`.
///
/// CIP-213: each branch may itself be a NEXT chain (`s.next`) —
/// [`stage_exports`] walks it — mirroring
/// `Engine::execute_call_scope_stage`'s identical runtime handoff.
fn branch_exports_with_union(
    stmt: &Statement,
    imported: &IdentHashSet<SmallName>,
    outer_scope: &IdentHashSet<SmallName>,
) -> Result<IdentHashSet<SmallName>, EngineError> {
    let mut exported = IdentHashSet::default();
    for s in union_chain(stmt) {
        exported.extend(stage_exports(
            s,
            imported,
            &IdentHashSet::default(),
            outer_scope,
        )?);
    }
    Ok(exported)
}

/// One NEXT chain's export, stage by stage: walk this stage (so Rule
/// 4/5/8/10 are checked throughout), then either hand its projection to
/// the following stage as `carry` — an earlier stage's export is consumed
/// by the next stage, not exposed to the enclosing scope — or, for the
/// final stage, check the export collision and return its exports. Imported
/// names stay visible in every statement of the chain via
/// [`walk_branch_seeded`] seeding `local_scope` from
/// `imported.union(carry)` — the one owner of that invariant.
fn stage_exports(
    stage: &Statement,
    imported: &IdentHashSet<SmallName>,
    carry: &IdentHashSet<SmallName>,
    outer_scope: &IdentHashSet<SmallName>,
) -> Result<IdentHashSet<SmallName>, EngineError> {
    // The sink collects the stage's export set; a stage whose walk never
    // fires a Return/Finish leaves it empty, which is already the
    // intended carry for the next stage.
    let mut stage_export: IdentHashSet<SmallName> = IdentHashSet::default();
    walk_branch_seeded(&stage.clauses, imported, carry, &mut |exports| {
        stage_export = exports;
        Ok(())
    })?;
    match &stage.next {
        Some(next) => {
            // An earlier stage's projection is consumed by the following
            // NEXT stage, so re-projecting an *imported* name there
            // shadows the enclosing binding the chain is meant to keep
            // visible (CIP-213 `NextStatementAcceptance` "Should fail due
            // to redeclaration of constant 2": `CALL (a) { ... RETURN a, b
            // NEXT ... }` is 42N07). The final stage's export is handled
            // below; here it is only the mid-chain re-projection.
            reject_export_collision(&stage_export, imported)?;
            stage_exports(next, imported, &stage_export, outer_scope)
        }
        None => {
            reject_export_collision(&stage_export, outer_scope)?;
            Ok(stage_export)
        }
    }
}

fn walk_conditional_bodies(
    cc: &ConditionalClause,
    imported: &IdentHashSet<SmallName>,
    carry: &IdentHashSet<SmallName>,
    sink: &mut dyn FnMut(IdentHashSet<SmallName>) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let seed = branch_seed(imported, carry);
    for branch in &cc.branches {
        check_expr_vars_defined(&branch.predicate, &seed)?;
    }
    // Every branch body, plus the ELSE body, each with its own UNION
    // chain — the one enumeration.
    for body in conditional_bodies(cc) {
        for s in union_chain(body) {
            walk_branch_seeded(&s.clauses, imported, carry, &mut *sink)?;
        }
    }
    Ok(())
}

/// Strict, top-level entry point (CIP-141/CIP-218 Rules 1/4/5/8/9/10):
/// recursively validates every `CALL (...) { ... }` clause anywhere in
/// `stmt` (including inside naked `CALL { ... }` bodies and UNION chains,
/// at arbitrary nesting depth).
pub fn validate_call_scope_clauses(stmt: &Statement) -> Result<(), EngineError> {
    walk_union_chain(stmt, IdentHashSet::default())
}

/// One expression subquery's body (`EXISTS` / `COUNT` / `COLLECT`
/// `{ … }`), seen against the enclosing row: the body's frame is
/// isolated — its own bindings may shadow outer names, nothing inside
/// it collides — so this walk carries no collision or alias rule, only
/// the read resolution: every projection item (a WITH's items and
/// trailing `WHERE`/`ORDER BY`/`SKIP`/`LIMIT`, a RETURN's items and
/// trailing page, an `UNWIND`'s source) resolves against the enclosing
/// names plus the body's own bindings, with `advance_scope` threading
/// the one lifecycle across the clauses, UNION arms, nested bodies and
/// `NEXT` stages — an unbound name, including one inside the operand a
/// boolean constant fold later discards, is the compile-time
/// `UndefinedVariable` here like everywhere else.
pub(crate) fn validate_subquery_body_items(
    stmt: &Statement,
    enclosing: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for arm in union_chain(stmt) {
        let mut scope = enclosing.clone();
        let mut stage = arm;
        loop {
            for clause in &stage.clauses {
                match clause {
                    Clause::Return(rc) => {
                        check_return_references(rc, &scope)?;
                        // A terminal RETURN is the stage's export: its
                        // names are the carry the following `NEXT`
                        // stage reads (a star passes the frame through).
                        scope = projected_names(&rc.items, &scope);
                    }
                    Clause::With(wc) => {
                        check_with_references(wc, &scope, &projected_names(&wc.items, &scope))?;
                    }
                    Clause::Unwind(uw) => check_expr_vars_defined(&uw.expr, &scope)?,
                    Clause::LoadCSV(lc) => check_expr_vars_defined(&lc.source, &scope)?,
                    Clause::CallSubquery(csq) => {
                        validate_subquery_body_items(&csq.statement, &scope)?;
                    }
                    Clause::Conditional(cc) => {
                        for body in conditional_bodies(cc) {
                            validate_subquery_body_items(body, &scope)?;
                            // The conditional's exports — every branch
                            // reports the same names — are the frame the
                            // following `NEXT` stage reads.
                            scope.extend(compute_subquery_output_vars(body).unwrap_or_default());
                        }
                    }
                    _ => {}
                }
                advance_scope(&mut scope, clause);
                // The enclosing names stay referenceable through the
                // body's own projections — an expression subquery's
                // frame reads the outer row at every clause, the same
                // stickiness a scope-clause body gives its imports.
                scope.extend(enclosing.iter().cloned());
            }
            match &stage.next {
                Some(next) => stage = next,
                None => break,
            }
        }
    }
    Ok(())
}

/// Walk one statement plus its whole `UNION` chain at top level: the one
/// spelling of the chain cursor the naked-CALL arm and both Conditional
/// bodies consult.
fn walk_union_chain(
    stmt: &Statement,
    base_scope: IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for s in union_chain(stmt) {
        walk_top_level(s, base_scope.clone())?;
    }
    Ok(())
}

/// The naked `CALL { … }` arm of the top-level walk: recurse into the body
/// (to catch a nested scope-clause CALL; a naked call adds no whole-row
/// visibility restriction, the body still sees the outer row), then
/// reject an *export* that collides with the outer scope, and bind the
/// exports into the caller's scope.
///
/// 3.3(f): a naked `CALL { ... }` whose terminal projection exports a name
/// already bound in the outer scope collides when its row is joined back
/// into the outer row -- a compile-time error, verbatim from live Neo4j
/// Cypher 25: `WITH 5 AS x CALL { RETURN 1 AS x }` raises "Variable `x`
/// already declared in outer scope" (SyntaxError / VariableAlreadyBound).
fn walk_naked_call(
    csq: &CallSubqueryClause,
    scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    walk_union_chain(&csq.statement, scope.clone())?;
    let exports = super::call_subquery_exports(csq, scope);
    reject_export_collision(&exports, scope)?;
    bind_call_exports(scope, csq, exports);
    Ok(())
}

/// Walk one statement's own clauses (no `UNION` chain — [`walk_union_chain`]
/// owns the cursor over the chain, so no statement is walked twice). The
/// walk threads the one sound name-scope lifecycle ([`advance_scope`]'s
/// accumulation policy), and its `WITH` and `RETURN` arms add the strict
/// reference checks the scope-clause bodies run
/// ([`check_with_references`]' item and `WHERE` resolution,
/// [`check_non_star_items_defined`]'s item resolution): an unbound name
/// in a projection item — including one inside the operand a boolean
/// constant fold later discards, which the planner's post-lowering
/// binder can no longer see — is the compile-time `UndefinedVariable`
/// here. Top-level and naked-CALL bodies have no scope-clause imports,
/// so no redeclaration can fire and no name is ever star-excluded; the
/// checks are read-only, the rebuild stays [`advance_scope`]'s one
/// spelling. The top-level `RETURN *` empty-scope rejection stays with
/// its own pass (its top-level wording), so the `RETURN` arm checks the
/// non-star items only. A naked `CALL` gets the full walk recursion here
/// (its body sees the outer row), while a scope-clause CALL resolves
/// through the shared [`resolve_and_bind_call`] binding core.
fn walk_top_level(
    stmt: &Statement,
    base_scope: IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    let mut scope = base_scope.clone();
    check_brace_return_items_aliased(stmt)?;
    for clause in &stmt.clauses {
        match clause {
            Clause::CallSubquery(csq) => {
                check_call_return_items_aliased(&csq.statement)?;
                reject_naked_call_shape(csq)?;
                match &csq.scope {
                    CallScope::None => walk_naked_call(csq, &mut scope)?,
                    _ => {
                        resolve_and_bind_call(csq, &mut scope)?;
                    }
                }
            }
            // CIP-135: recurse into every branch/ELSE body (and their own
            // UNION chains) so a nested scope-clause `CALL (...) { ... }`
            // inside a `WHEN`/`ELSE` body still gets every scope-clause
            // check. `Clause::Conditional` is always the sole clause of
            // whatever list it's in, so there is no "after" scope to
            // thread back out from it.
            Clause::Conditional(cc) => {
                for body in conditional_bodies(cc) {
                    walk_union_chain(body, scope.clone())?;
                }
            }
            // The strict reference checks the scope-clause bodies run,
            // read-only against the input scope — then the lifecycle
            // fold below rebuilds it, the one spelling of the rebuild.
            Clause::With(wc) => {
                check_with_references(wc, &scope, &projected_names(&wc.items, &scope))?;
                advance_scope(&mut scope, clause);
            }
            // An UNWIND's source expression resolves against the input
            // before the fold could hide a reference in it; a LOAD CSV
            // source reads the same view.
            Clause::Unwind(uw) => {
                check_expr_vars_defined(&uw.expr, &scope)?;
                advance_scope(&mut scope, clause);
            }
            Clause::LoadCSV(lc) => {
                check_expr_vars_defined(&lc.source, &scope)?;
                advance_scope(&mut scope, clause);
            }
            // A procedure call's trailing WHERE resolves against the
            // input plus the yields it filters.
            Clause::CallProcedure(cp) => {
                if let Some(w) = &cp.where_expr {
                    let mut view = scope.clone();
                    view.extend(cp.yields.effective_names());
                    check_expr_vars_defined(w, &view)?;
                }
                advance_scope(&mut scope, clause);
            }
            Clause::Return(rc) => {
                check_return_references(rc, &scope)?;
            }
            // Every other clause rides the one scope-lifecycle fold
            // [`advance_scope`]: introduced names come from the one
            // accumulation policy (`validate::clause_introduced_names`),
            // a WITH replaces the scope — no second clause-by-clause
            // vocabulary here.
            other => advance_scope(&mut scope, other),
        }
    }
    Ok(())
}
