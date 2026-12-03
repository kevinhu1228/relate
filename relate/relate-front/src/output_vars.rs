//! Subquery output-variable analysis: simulate a (sub)query's column-name
//! evolution to find what its terminal projection exports.
//!
//! [`compute_subquery_output_vars`] / [`compute_subquery_output_vars_seeded`]
//! walk the clause list the way scope flows through it (MATCH/CREATE/MERGE
//! bind, WITH/RETURN project, `*` passes through) and report the names the
//! terminal projection would emit; [`local_stage_output_vars`] is the
//! single-stage base case. The scope validator's `CallSubquery` importing
//! WITH check consumes this family; [`crate::call_scope`] and this module
//! are mutually recursive by nature (a CALL body's exports are its own
//! terminal projection, and a stage's CALL clause binds those exports), so
//! the one scope-lifecycle fold ([`crate::call_scope::advance_scope`]) lives
//! with `call_scope` and this module calls into it.

use crate::ident_hash::IdentHashSet;
use relate_names::SmallName;

use relate_parser::{Clause, Statement};

use crate::ast::collect::{clause_introduced_names, is_updating_clause, projected_names};
use crate::show_columns::is_catalog_clause;

/// Simulates the column-name evolution through `stmt`'s own MATCH/WITH/
/// UNWIND/RETURN clauses to determine what its terminal projection (last
/// RETURN, or a trailing WITH such as `EXISTS { WITH * }`) would output.
/// Used by the scope validator's `CallSubquery` legacy-importing-WITH
/// check (`crate::validate::scope`) to see whether an imported outer
/// variable gets re-exported by a later `*`.
pub(crate) fn compute_subquery_output_vars(stmt: &Statement) -> Option<IdentHashSet<SmallName>> {
    compute_subquery_output_vars_seeded(stmt, &IdentHashSet::default())
}

/// Like `compute_subquery_output_vars`, but starts the walk with `seed`
/// already bound rather than an empty set -- used when the subquery's own
/// first clause is a legacy `WITH *` importing form, so a `*` there (and
/// any later un-narrowed `*`) correctly resolves to the outer imported
/// names instead of nothing. CIP-213: also recurses into a `.next` chain,
/// so the *true* terminal projection of a (possibly NEXT-chained) body is
/// found -- e.g. a naked `CALL { RETURN 1 AS x NEXT RETURN x + 1 AS y }`
/// exports `y`, not `x`.
pub(crate) fn compute_subquery_output_vars_seeded(
    stmt: &Statement,
    seed: &IdentHashSet<SmallName>,
) -> Option<IdentHashSet<SmallName>> {
    let local = local_stage_output_vars(stmt, seed);
    match &stmt.next {
        Some(next_stmt) => {
            compute_subquery_output_vars_seeded(next_stmt, &local.unwrap_or_default())
        }
        None => local,
    }
}

/// The declared output of `stmt`'s *own* clause list alone, ignoring any
/// `.next` chain -- exactly what this one stage projects. This is the
/// single-stage base case of `compute_subquery_output_vars_seeded`'s
/// NEXT-chain recursion: it needs precisely *this* stage's own
/// contribution to seed the next one, where recursing further would
/// compute something about a *later* stage's own downstream chain.
fn local_stage_output_vars(
    stmt: &Statement,
    seed: &IdentHashSet<SmallName>,
) -> Option<IdentHashSet<SmallName>> {
    let mut bound: IdentHashSet<SmallName> = seed.clone();
    let mut last_projection: Option<IdentHashSet<SmallName>> = None;
    for clause in &stmt.clauses {
        // Each arm yields the projection standing after its clause: a
        // binding clause voids it (`None`), a projecting clause sets it, and
        // a clause this stage ignores leaves it as it was.
        last_projection = match clause {
            // Every binding clause rides the one scope-lifecycle fold
            // ([`crate::call_scope::advance_scope`]): MATCH (pattern and
            // SCORE variable), UNWIND, a CALL subquery's exports, and every
            // updating clause (CREATE/MERGE bind; DELETE/SET/REMOVE/FOREACH
            // introduce nothing) bind and void the projection. A write
            // clause after the last projection means the body does not
            // conclude with that projection: `WITH n DETACH DELETE n` (the
            // legacy importing-WITH idiom, ADR-0210) exports nothing, so the
            // importing WITH must not be mistaken for the terminal
            // projection -- otherwise the CALL collision check reports the
            // imported name as re-exported (`VariableAlreadyBound`). The
            // updating set is the shared classification, never a hand-listed
            // subset of it.
            Clause::Match(_) | Clause::Unwind(_) | Clause::CallSubquery(_) => {
                crate::call_scope::advance_scope(&mut bound, clause);
                None
            }
            c if is_updating_clause(c) => {
                crate::call_scope::advance_scope(&mut bound, clause);
                None
            }
            // A WITH replaces the scope (the fold's projection arm) and
            // is itself the standing projection.
            Clause::With(_) => {
                crate::call_scope::advance_scope(&mut bound, clause);
                Some(bound.clone())
            }
            Clause::Return(rc) => Some(projected_names(&rc.items, &bound)),
            // CIP-140/CIP-213: FINISH is always terminal (enforced
            // elsewhere) and exports nothing -- neither back into an
            // enclosing CALL's outer scope, nor (CIP-213) forward into a
            // following NEXT stage.
            Clause::Finish => Some(IdentHashSet::default()),
            // CIP-46/CIP-187: a SHOW clause introduces its YIELD'd (or,
            // bare/`YIELD *`, its default/full catalog) column names into
            // scope, same as `call_subquery_exports`'s identical handling
            // of these clauses -- needed so a naked `CALL { SHOW
            // CONSTRAINTS }` (no RETURN inside the body at all) correctly
            // reports its SHOW clause's own default columns as what the
            // CALL exports, rather than nothing (`CALL {
            // SHOW CONSTRAINTS } RETURN name, enforcedLabel`).
            c if is_catalog_clause(c) => {
                let cols = clause_introduced_names(c);
                bound.extend(cols.iter().cloned());
                Some(cols)
            }
            // CIP-135: a conditional clause is always the sole clause of
            // its list, so `bound` here is exactly `seed`. Every
            // branch/ELSE body projects the same output names (validated
            // separately), so any one of them (preferring the first WHEN branch,
            // falling back to ELSE) represents the whole clause's output.
            Clause::Conditional(cc) => {
                let inner = cc.representative_body();
                inner.and_then(|s| compute_subquery_output_vars_seeded(s, &bound))
            }
            _ => last_projection.take(),
        };
    }
    last_projection
}
