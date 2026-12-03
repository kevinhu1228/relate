//! The `CALL (...) { ... }` variable scope clause + `RETURN *`
//! exclusion, shared between `validate.rs` (compile-time reference
//! visibility, shadowing and star-exclusion checks) and `engine.rs`
//! (execution: scoped row seeding, always-referenceable import
//! reinjection, star-exclusion filtering).
//!
//! Core model: a scope-clause `CALL (...) { ... }` body is walked clause by
//! clause, threading two sets alongside the ordinary projected columns:
//!
//! - `imported`: the fixed set of variable names the scope clause pulled in
//!   (from `CallScope::Vars`/`Wildcard`), constant for the whole body.
//! - `excluded`: the subset of `imported` that star exclusion still hides
//!   from a `RETURN *`/`WITH *` star expansion -- initially all of
//!   `imported`, and removed from (i.e. "promoted" to star-visible) only
//!   when a `WITH` clause consists *solely* of bare pass-through references
//!   to already-excluded imported names (mirroring the reference
//!   `WITH a` example). A name bundled into a larger WITH item list
//!   alongside anything else (a computed expression, a fresh binding, or a
//!   `*`) is not promoted -- matching the observed (if not fully
//!   doc-justified) Neo4j behavior in the nested-scope-subquery case, where
//!   an inner CALL's imported variable resurfaces via a `WITH x, y, z`
//!   pass-through mixed with newly-computed names without tripping the
//!   export-collision check.
//!
//! `imported` is also *always* layered back on top of the ordinary
//! projected scope after every clause (a globally referenced import
//! cannot be delisted by a later WITH), independent of `excluded`.
//!
//! The module is one family split across two files (the LABS-311 size
//! gate): this root holds the shared policy vocabulary (the collision,
//! binding and item-reference checks every walker reads) and the one
//! lenient boundary, while `walk` holds the statement walkers, their arm
//! policies and the export walks that collect a body's output names —
//! the file boundary follows the call graph, the walkers drive
//! everything below them.

use relate_error::{EngineError, ErrorKind};
use relate_names::SmallName;

use relate_parser::{
    CallScope, CallSubqueryClause, Clause, ConditionalClause, Expr, PatternPath, ReturnClause,
    ReturnItem, Statement, WithClause,
};

use crate::ast::collect::{
    check_expr_vars_defined, clause_introduced_names, pattern_vars, projected_names, union_chain,
};
use crate::ast::naming::item_needs_alias;
use crate::ident_hash::{IdentBuildHasher, IdentHashSet};

mod walk;

pub use walk::validate_call_scope_clauses;
pub(crate) use walk::validate_subquery_body_items;

/// The `REPORT STATUS AS <var>` binding a CALL subquery's trailing `IN
/// TRANSACTIONS` production adds to the enclosing scope (CIP-30): the
/// one extraction every reader of the binding shares — this module's
/// [`bind_call_exports`] arms and the two `validate` walkers that bind
/// it into their own carriers. Newness of the name is
/// `validate_variable_types`'s check; this is only the visibility.
pub(crate) fn status_binding(csq: &CallSubqueryClause) -> Option<&SmallName> {
    csq.in_transactions
        .as_ref()
        .and_then(|cit| cit.report_status.as_ref())
}

/// What a CALL subquery clause adds to the enclosing scope: its body's
/// exports plus the `REPORT STATUS AS` binding — the one spelling for
/// every CallSubquery arm in this module, so the walkers thread one
/// rule instead of an extend plus a per-arm status patch.
fn bind_call_exports(
    scope: &mut IdentHashSet<SmallName>,
    csq: &CallSubqueryClause,
    exports: IdentHashSet<SmallName>,
) {
    scope.extend(exports);
    if let Some(var) = status_binding(csq) {
        scope.insert(var.clone());
    }
}

/// The one construction site for an outer-scope collision: a subquery
/// output (or CALL export) re-declares a name the enclosing scope already
/// binds. Neo4j's verbatim text names the offender (CIP-218 interactions
/// [1]-[3]); every outer-scope guard routes through here so the diagnostic
/// cannot drift into unnamed variants. Lives at the crate root (its
/// consumers are this module and `validate::scope`, which imports
/// downward from here).
pub(crate) fn duplicate_outer_variable(name: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::VariableAlreadyBound,
        format!("Variable `{name}` already declared in outer scope"),
    )
}

/// The colliding export reported when an outer-scope collision check
/// fires: the
/// lexicographically smallest colliding name, not whichever a hash
/// iteration yields first — the rejection set is unchanged, the error
/// text is run-to-run deterministic.
fn smallest_collision<'a>(
    exports: &'a IdentHashSet<SmallName>,
    outer: &IdentHashSet<SmallName>,
) -> Option<&'a SmallName> {
    exports.iter().filter(|n| outer.contains(*n)).min()
}

/// The per-stage export collision check, the one spelling for both a NEXT
/// chain's mid-stage (against the imported names) and final-stage (against
/// the enclosing scope) export: a colliding export name is the
/// duplicate-outer-variable rejection.
fn reject_export_collision(
    exports: &IdentHashSet<SmallName>,
    against: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    if let Some(n) = smallest_collision(exports, against) {
        return Err(n.with_str(duplicate_outer_variable));
    }
    Ok(())
}

/// Inserts a freshly-bound variable name (MATCH/MERGE pattern var, UNWIND
/// alias, CALL procedure yield) into `local_scope`, raising the
/// shadowing error if it collides with an imported name --
/// these binding forms can never be a legitimate pass-through the way a
/// `WITH` item can.
fn check_and_insert(
    name: &SmallName,
    imported: &IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    if imported.contains(name) {
        return Err(name.with_str(shadow_error));
    }
    local_scope.insert(name.clone());
    Ok(())
}

pub(super) fn shadow_error(name: &str) -> EngineError {
    EngineError::semantic(
        ErrorKind::VariableShadowing,
        format!(
            "the variable `{name}` is shadowing a variable with the same name from the outer scope and needs to be renamed"
        ),
    )
}

/// Like `check_and_insert`, but for a MATCH/MERGE/CREATE pattern-element
/// variable specifically: reusing a variable that's already bound (whether
/// imported or bound earlier in this same body) in a pattern position is a
/// *reference* -- constraining the pattern to that already-known node/
/// relationship, or attaching a new relationship to it -- never a fresh
/// declaration, so it's never import shadowing (the same "pattern reuse
/// isn't shadowing" carve-out the planner applies to EXISTS/COUNT/COLLECT
/// bodies on the lowered IR). Only a name genuinely new to this pattern
/// goes through the real shadow check.
fn check_and_insert_pattern_var(
    name: &SmallName,
    imported: &IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    if local_scope.contains(name) {
        return Ok(());
    }
    check_and_insert(name, imported, local_scope)
}

/// The MATCH/CREATE/MERGE arms' one pattern-binding loop: every variable of
/// every path — the path variable first, then its elements' — is checked
/// against the imported set and inserted into the scope. MERGE passes its
/// single pattern as a one-element slice, so the three arms state the same
/// policy once.
fn bind_pattern_vars_checked(
    paths: &[PatternPath],
    imported: &IdentHashSet<SmallName>,
    local_scope: &mut IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for name in pattern_vars(paths) {
        check_and_insert_pattern_var(name, imported, local_scope)?;
    }
    Ok(())
}

/// The CIP-135 Conditional arm's policy, one sibling helper beside
/// [`apply_with_to_scope`]/[`return_exports`] so the walker stays a
/// clause dispatch: a `WHEN/ELSE` clause is always the sole element of
/// the clause list it appears in (see `ConditionalClause`'s doc
/// comment), so nothing beyond the seeded `imported ∪ carry` could have
/// been bound where it stands — the seed is derived here, once, and the
/// predicates are checked against exactly the visibility each branch
/// body is then walked with (`imported` for the shadowing and
/// star-exclusion policy sets, `carry` for reference-visibility). Every
/// branch reports the same exported names (enforced on the
/// lowered IR by the planner's `validate_conditional_returns`),
/// so the resulting union-of-exports is exactly that one shared set.
/// The one "every branch body, then the ELSE body" enumeration the
/// conditional walks share — the check_return recursion, the scope walk
/// and the nested-call walk all read it instead of re-spelling the
/// branches-then-else chain.
fn conditional_bodies(cc: &ConditionalClause) -> impl Iterator<Item = &Statement> {
    cc.branches
        .iter()
        .map(|b| &b.body)
        .chain(cc.else_body.iter())
}

/// The strict reference-visibility pre-check over a projection item
/// list, the one spelling both projection arms share: every non-star
/// item's expression must reference only visible names.
fn check_non_star_items_defined(
    items: &[ReturnItem],
    scope: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for item in items {
        if !item.all {
            check_expr_vars_defined(&item.expr, scope)?;
        }
    }
    Ok(())
}

/// The ORDER BY / SKIP / LIMIT expressions a projection trails: each
/// resolves against the clause's trailing view — the input plus the
/// projection's own output names (a WITH's aliases, a RETURN's). One
/// spelling for both projection clauses and both walkers.
fn check_order_and_page(
    order_by: &[relate_parser::OrderByItem],
    skip: &Option<Expr>,
    limit: &Option<Expr>,
    view: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    for item in order_by {
        check_expr_vars_defined(&item.expr, view)?;
    }
    if let Some(expr) = skip {
        check_expr_vars_defined(expr, view)?;
    }
    if let Some(expr) = limit {
        check_expr_vars_defined(expr, view)?;
    }
    Ok(())
}

/// The strict reference checks a `WITH` projection owes, read-only over
/// the clause's input scope: every non-star item's expression resolves
/// against the input, and so do the trailing expressions — the `WHERE`,
/// which reads the input plus this projection's own output names
/// (`WITH p AS z WHERE z < 2`), and the `ORDER BY` / `SKIP` / `LIMIT`,
/// which read that same union. One spelling, shared by the strict
/// scope-clause bodies ([`apply_with_to_scope`]) and the top-level walk.
fn check_with_references(
    wc: &WithClause,
    local_scope: &IdentHashSet<SmallName>,
    projected: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    check_non_star_items_defined(&wc.items, local_scope)?;
    // Pre-sized (ADR-0505 §4): the union of two known-length sets.
    let mut trailing = IdentHashSet::with_capacity_and_hasher(
        local_scope.len() + wc.items.len(),
        IdentBuildHasher,
    );
    trailing.extend(local_scope.iter().cloned());
    trailing.extend(projected.iter().cloned());
    if let Some(w) = &wc.where_expr {
        check_expr_vars_defined(w, &trailing)?;
    }
    check_order_and_page(&wc.order_by, &wc.skip, &wc.limit, &trailing)
}

/// The RETURN arm's reference checks: every non-star item resolves
/// against the clause's input, and the trailing `ORDER BY` / `SKIP` /
/// `LIMIT` expressions against the input plus the RETURN's own output
/// names (an alias is orderable: `RETURN 1 AS a ORDER BY a`). One
/// spelling, shared by the strict bodies' `return_exports` (walk.rs)
/// and the top-level walk.
fn check_return_references(
    rc: &ReturnClause,
    scope: &IdentHashSet<SmallName>,
) -> Result<(), EngineError> {
    check_non_star_items_defined(&rc.items, scope)?;
    let projected = projected_names(&rc.items, &IdentHashSet::default());
    // Pre-sized (ADR-0505 §4): the union of two known-length sets.
    let mut trailing =
        IdentHashSet::with_capacity_and_hasher(scope.len() + projected.len(), IdentBuildHasher);
    trailing.extend(scope.iter().cloned());
    trailing.extend(projected.iter().cloned());
    check_order_and_page(&rc.order_by, &rc.skip, &rc.limit, &trailing)
}

/// Neo4j 42N21: every `RETURN` item a `CALL { … }` body projects must be
/// aliased, unless it is a bare variable or a map projection over one (both
/// carry an implicit name). `RETURN *` and `RETURN 1 AS x` pass; `RETURN 5`
/// and `RETURN 1 + 1` are rejected. The rule is CALL-subquery-only — a
/// `COUNT { RETURN 5 }` body keeps its unaliased item.
fn check_call_return_items_aliased(stmt: &Statement) -> Result<(), EngineError> {
    check_return_items_aliased(
        stmt,
        "Expression in CALL { RETURN ... } must be aliased (use AS).",
    )
}

/// 42N21 in the CIP-146 brace form: a brace-wrapped statement
/// (`{ MATCH (n) RETURN n.age }`) projects its columns the same way a CALL
/// body does, under the brace wording live 2026.10 reports.
fn check_brace_return_items_aliased(stmt: &Statement) -> Result<(), EngineError> {
    if !stmt.brace_wrapped {
        return Ok(());
    }
    check_return_items_aliased(
        stmt,
        "Expression in { RETURN ... } must be aliased (use AS).",
    )
}

/// The one item rule behind both 42N21 wordings: every RETURN item must
/// carry a name — one that needs no `AS` ([`item_needs_alias`]: an
/// alias, or an implicit name — a bare variable or a map projection
/// over one — paren-transparent, LABS-1615/1616, so `RETURN (n)` and
/// `RETURN (n {.p})` carry their names exactly like the unparenthesized
/// spellings, matching the top-level alias rule instead of diverging
/// from it). A `v.key` property access is deliberately not a member of
/// that vocabulary: it names a column top-level yet stays an expression
/// here — `CALL { MATCH (n) RETURN (n.p1) }` is the rejection its
/// unparenthesized twin gets.
fn check_return_items_aliased(stmt: &Statement, message: &str) -> Result<(), EngineError> {
    fn check_return(rc: &ReturnClause, message: &str) -> Result<(), EngineError> {
        for item in &rc.items {
            if item.all {
                continue;
            }
            if item_needs_alias(item) {
                return Err(EngineError::semantic(
                    ErrorKind::NoExpressionAlias,
                    message.to_string(),
                ));
            }
        }
        Ok(())
    }
    for arm in union_chain(stmt) {
        for clause in &arm.clauses {
            match clause {
                Clause::Return(rc) => check_return(rc, message)?,
                Clause::Conditional(cc) => {
                    for body in conditional_bodies(cc) {
                        check_return_items_aliased(body, message)?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// 42N3C: a naked `CALL { … }` (no scope clause) cannot directly enclose a
/// brace-wrapped SingleQuery or a `WHEN`/`ELSE` conditional query — live
/// 2026.10 reports "Not possible to enclose { ... } in 'CALL { ... }'. Use
/// 'CALL () { ... }' instead." for both; the scope-clause form accepts them.
fn reject_naked_call_shape(csq: &CallSubqueryClause) -> Result<(), EngineError> {
    if !matches!(csq.scope, CallScope::None) {
        return Ok(());
    }
    let conditional = union_chain(&csq.statement).any(|arm| {
        arm.clauses
            .iter()
            .any(|c| matches!(c, Clause::Conditional(_)))
    });
    // A composite brace arm (`CALL { { … UNION … } UNION { … } }`) arrives
    // through the parser's synthetic arm wrapper
    // (`CALL (*) { <braced arm> } RETURN *`), which resets the wrapper's own
    // `brace_wrapped`; the braced statement is the nested CALL's body.
    let braced = union_chain(&csq.statement).any(|arm| {
        arm.brace_wrapped
            || matches!(
                arm.clauses.as_slice(),
                [Clause::CallSubquery(inner), Clause::Return(_)]
                    if matches!(inner.scope, CallScope::Wildcard)
                        && inner.statement.brace_wrapped
                        && inner.statement.union.is_some()
            )
    });
    if conditional {
        return Err(EngineError::semantic(
            ErrorKind::InvalidClauseComposition,
            "InvalidClauseComposition: 42N3C Not possible to enclose WHEN ... THEN ... in 'CALL { ... }'. Use 'CALL () { ... }' instead.".to_string(),
        ));
    }
    if braced {
        return Err(EngineError::semantic(
            ErrorKind::InvalidClauseComposition,
            "InvalidClauseComposition: 42N3C Not possible to enclose { ... } in 'CALL { ... }'. Use 'CALL () { ... }' instead.".to_string(),
        ));
    }
    Ok(())
}

/// Advances a linear body's visible-variable `scope` past one clause: a
/// WITH replaces the scope (a projection — names it drops stop being
/// referenceable, under the one canonical [`projected_names`] star rule
/// every scope walk applies), a `CALL { }` extends it by its body's
/// exports (which depend on the scope so far), and every other clause
/// extends it by its introduced names (a RETURN introduces none, so
/// advancing past one is a no-op). The one scope-lifecycle fold the
/// validators that walk clauses in order share.
pub(crate) fn advance_scope(scope: &mut IdentHashSet<SmallName>, clause: &Clause) {
    match clause {
        Clause::With(wc) => *scope = projected_names(&wc.items, scope),
        Clause::CallSubquery(csq) => {
            // Lenient by design (see `call_subquery_exports`): the strict
            // scope pass runs first.
            let exports = call_subquery_exports(csq, scope);
            bind_call_exports(scope, csq, exports);
        }
        other => scope.extend(clause_introduced_names(other)),
    }
}

/// Lenient (never errors) computation of the variable names a `CALL
/// (...) { ... }` clause exports into the outer row, given the outer scope
/// at that point. The one lenient boundary of the module: the walk itself
/// is unconditionally strict, and the `unwrap_or_default` here discards
/// only errors of a query the strict top-level pass
/// ([`validate_call_scope_clauses`]) has already reported — every caller
/// of this runs after that pass in the validation battery, so an `Err`
/// can only mean "nothing to export". Used by scope-accumulation passes
/// elsewhere in `validate.rs` that need to know what a CALL clause makes
/// available afterward.
pub(crate) fn call_subquery_exports(
    csq: &CallSubqueryClause,
    outer_scope: &IdentHashSet<SmallName>,
) -> IdentHashSet<SmallName> {
    walk::resolve_nested_call(csq, outer_scope).unwrap_or_default()
}

#[cfg(test)]
mod tests;
