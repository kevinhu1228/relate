//! The name-collection family of the expression walkers
//! ([`references_any`], [`expr_vars`], [`label_expr_vars`],
//! [`path_pattern_vars`]): the folds over the scope model
//! ([`walk_scope_children`](super::walk_scope_children)) that read which
//! names an expression uses — split from the `Expr` traversal core in
//! the parent (the LABS-311 size gate).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::ops::ControlFlow;

use relate_names::SmallName;

use super::{each_label_expr_child, reads, walk_scope_children, ChildScope};
use crate::walk_query::{
    clause_patterns, path_pattern_mentions, pattern_anchor_variables, walk_query_with_roles,
    ExprRole,
};
use crate::{Bearing, CallScope, Clause, Expr, LabelExpr, MapProjectionItem, PathPattern, Query};

/// The names a map projection's shorthand items read (`{n, .name, k: v}` reads
/// `n`; `k: v` reads only what `v` reads). One policy both free-variable
/// walkers consult — the shorthand item is a name, not an expression, so it is
/// invisible to [`Expr::children`].
pub fn map_projection_shorthand_names(
    items: &[MapProjectionItem],
) -> impl Iterator<Item = &SmallName> {
    items.iter().filter_map(|item| match item {
        MapProjectionItem::Variable { name } => Some(name),
        MapProjectionItem::KeyValue { .. }
        | MapProjectionItem::Property { .. }
        | MapProjectionItem::AllProperties => None,
    })
}

/// Whether a fold over an expression's own-scope reads enters the
/// per-element bodies of the identifier-binding variants (comprehension,
/// quantifier, `reduce`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ElementBodies {
    /// Descend them with the element's identifiers bound: a read of such an
    /// identifier is not a read of an outer name, any other name is.
    Enter,
    /// Leave them out: they read names of their own scope, never the row.
    Skip,
}

/// What a fold over an expression's own-scope reads does at a
/// payload-bearing variant ([`Expr::bearing`]: a subquery body, a pattern
/// form).
#[derive(Clone, Copy, PartialEq, Eq)]
enum NestedForms {
    /// Opaque: the body opens its own scope and reads no name of this one.
    Opaque,
    /// The documented over-approximation: every name the subquery body or
    /// pattern mentions is read, collected once per such form.
    Mentions,
}

/// The policy of one own-scope read fold: the two axes on which its
/// consumers differ.
#[derive(Clone, Copy)]
struct ReadPolicy {
    elements: ElementBodies,
    nested: NestedForms,
}

/// The one fold over the scope model ([`walk_scope_children`]) every
/// read-set walker ([`references_any`], [`expr_row_vars`], [`expr_vars`],
/// [`all_vars_satisfy`], [`single_var_of`]) is: every unbound name `expr`
/// reads from *its own* scope — a bare variable and a map projection's
/// shorthand items — is handed to `read`, which answers whether to stop.
/// `policy` decides the per-element bodies and the payload-bearing
/// variants; the walkers differ only in that policy and in the leaf they
/// feed.
fn own_scope_reads(
    expr: &Expr,
    bound: &mut Vec<SmallName>,
    policy: ReadPolicy,
    read: &mut impl FnMut(&SmallName) -> ControlFlow<()>,
) -> ControlFlow<()> {
    if let Expr::Variable(name) = expr {
        if reads(name, bound) {
            read(name)?;
        }
        return ControlFlow::Continue(());
    }
    // A payload-bearing variant's names come from its payload, through the
    // one classification every payload-bearing walker reads.
    match (expr.bearing(), policy.nested) {
        (None, _) => {}
        (Some(_), NestedForms::Opaque) => return ControlFlow::Continue(()),
        (Some(Bearing::Subquery(query)), NestedForms::Mentions) => {
            let mut names = BTreeSet::new();
            exists_outer_vars(query, &mut names);
            for name in &names {
                read(name)?;
            }
            return ControlFlow::Continue(());
        }
        (Some(Bearing::Pattern(path)), NestedForms::Mentions) => {
            let mut names = HashSet::new();
            path_pattern_mentions(path, &mut names);
            for name in &names {
                read(&SmallName::from_name(name))?;
            }
            return ControlFlow::Continue(());
        }
    }
    // A map projection's shorthand items are reads the children walk cannot
    // see (`MapProjectionItem::Variable` is a name, not an expression): fed
    // through the one shared policy, then the value expressions descend as
    // usual.
    if let Expr::MapProjection { items, .. } = expr {
        for name in map_projection_shorthand_names(items) {
            if reads(name, bound) {
                read(name)?;
            }
        }
    }
    let mut flow = ControlFlow::Continue(());
    walk_scope_children(expr, &mut |child, scope| {
        if flow.is_break() {
            return;
        }
        flow = match scope {
            ChildScope::Enclosing => own_scope_reads(child, bound, policy, read),
            ChildScope::Element(_) if policy.elements == ElementBodies::Skip => {
                ControlFlow::Continue(())
            }
            ChildScope::Element(bound_names) => {
                let mark = bound.len();
                bound.extend(bound_names);
                let flow = own_scope_reads(child, bound, policy, read);
                bound.truncate(mark);
                flow
            }
        };
    });
    flow
}

/// The policy of the walkers over the whole expression
/// ([`expr_vars`], [`all_vars_satisfy`], [`single_var_of`]): element
/// bodies entered, nested forms over-approximated by their mentions.
const WHOLE_EXPR: ReadPolicy = ReadPolicy {
    elements: ElementBodies::Enter,
    nested: NestedForms::Mentions,
};

/// Whether `expr` references any of `names` from *its own* scope.
///
/// [`own_scope_reads`] with the per-element bodies entered and nested
/// forms opaque: an identifier a comprehension/quantifier/`reduce` binds
/// ([`Expr::binds_identifiers`]) is not a reference to an outer name —
/// only the variant's *source* expression is evaluated outside that
/// binding. The one predicate the CALL-subquery importing-WITH rule uses
/// to decide whether a projection reads the enclosing scope.
pub fn references_any(expr: &Expr, names: &HashSet<String>) -> bool {
    // The String-keyed read set is probed through the allocation-free text
    // bridge (with_str), never a per-lookup to_string.
    own_scope_reads(
        expr,
        &mut Vec::new(),
        ReadPolicy {
            elements: ElementBodies::Enter,
            nested: NestedForms::Opaque,
        },
        &mut |name| {
            if name.with_str(|text| names.contains(text)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )
    .is_break()
}

/// Whether every variable `expr` reads satisfies `ok` — [`expr_vars`]'s
/// read set tested in place through the one fold ([`own_scope_reads`]),
/// with no collected set and no per-name `String`, stopping at the first
/// name that fails. The readiness predicates run this per candidate, where
/// the collecting form's allocations dominated.
pub fn all_vars_satisfy(expr: &Expr, ok: impl Fn(&str) -> bool) -> bool {
    own_scope_reads(expr, &mut Vec::new(), WHOLE_EXPR, &mut |name| {
        if name.with_str(&ok) {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    })
    .is_continue()
}

/// Collect the variable names an expression references, comprehension- and
/// reduce-bound identifiers excluded.
///
/// For pattern variants the pattern's own variable names are included: the
/// executor's column analysis treats them as values the expression needs
/// from the surrounding row. Subquery variants contribute every variable
/// name mentioned in the subquery (an over-approximation of the outer
/// references, matching the historical executor behaviour).
///
/// This is [`references_any`]'s scope model over a collecting leaf, with
/// the one policy difference that payload-bearing variants contribute
/// their mentions instead of being opaque ([`WHOLE_EXPR`]).
pub fn expr_vars(expr: &Expr, out: &mut HashSet<String>) {
    // Map-bridge: the String-keyed variable sink stays until the typed
    // expr_vars sink (LABS-936) lands; the text render happens once per
    // collected name, at this feed.
    let _ = own_scope_reads(expr, &mut Vec::new(), WHOLE_EXPR, &mut |name| {
        out.insert(name.to_string());
        ControlFlow::Continue(())
    });
}

/// The sole variable referenced by `expr`, or `None` when `expr` references
/// zero variables or two or more distinct variables. Short-circuits on the
/// second distinct variable without allocating a set.
pub fn single_var_of(expr: &Expr) -> Option<SmallName> {
    let mut found: Option<SmallName> = None;
    let single = own_scope_reads(
        expr,
        &mut Vec::new(),
        WHOLE_EXPR,
        &mut |name| match &found {
            None => {
                found = Some(name.clone());
                ControlFlow::Continue(())
            }
            Some(existing) if existing == name => ControlFlow::Continue(()),
            Some(_) => ControlFlow::Break(()),
        },
    );
    if single.is_continue() {
        found
    } else {
        None
    }
}

/// Collect the variable names an expression reads from the **current row**
/// — [`expr_vars`] with every nested scope's reads left out: a subquery
/// expression's body (`EXISTS` / `COUNT` / `COLLECT`), a pattern predicate
/// or path expression, and a comprehension's / quantifier's / reduce's
/// per-element bodies read names of their own scope, never this row.
///
/// The consumers are the projections that end an input name's scope: after
/// a `DISTINCT` or aggregating `WITH`/`RETURN`, its `WHERE` / `ORDER BY`
/// may only read what the projection exposes, so a subquery body there
/// that re-uses a dropped name binds it fresh (Neo4j-verified; REL8-2023
/// issue 64) — seeding the body from the row would pin it to the dropped
/// value. A name the projection does expose is in the emitted row anyway,
/// so a body's correlation on it needs no seed either.
pub fn expr_row_vars(expr: &Expr, out: &mut HashSet<String>) {
    // Collecting, never stopping: [`own_scope_reads`] with the per-element
    // bodies left out.
    let _ = own_scope_reads(
        expr,
        &mut Vec::new(),
        ReadPolicy {
            elements: ElementBodies::Skip,
            nested: NestedForms::Opaque,
        },
        &mut |name| {
            out.insert(name.to_string());
            ControlFlow::Continue(())
        },
    );
}

/// Variables referenced by the dynamic (`$(…)`) parts of a label
/// expression: a fold over `each_label_expr_child`, the one enumeration
/// of the `LabelExpr` structure. The variant vocabulary is matched in
/// that helper alone, so a new `LabelExpr` variant fails compilation
/// there and is picked up here without a second match to keep aligned.
pub fn label_expr_vars(expr: &LabelExpr, out: &mut HashSet<String>) {
    each_label_expr_child(expr, &mut |child| expr_vars(child, out));
}

/// Node variables, then rel variables, of a path pattern's compact view
/// (`nodes`/`rels`) — the path variable excluded. Compact-view only:
/// lowering clears `nodes`/`rels` when an element is non-alternating or
/// quantified (see `walk_query`'s rule), so such a pattern yields nothing.
pub fn path_pattern_vars(path: &PathPattern) -> impl Iterator<Item = &SmallName> {
    path.nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .chain(path.rels.iter().filter_map(|r| r.variable.as_ref()))
}

/// Every name a subquery body mentions — the over-approximation
/// documented on [`expr_vars`]. The scan is the canonical clause walk,
/// not a slot list: every Read-role expression ([`walk_query_with_roles`]
/// owns the slot enumeration — a projection's `group_by`, a CALL's
/// `where`, a search spec, a `SET` value, and the UNION arms, `NEXT`
/// stages and nested bodies a hand-enumerated parts walk cannot reach),
/// plus every name a clause's patterns mention ([`path_pattern_mentions`]:
/// a pattern's names are values the expression needs from the surrounding
/// row, `expr_vars`'s documented rule — a `CREATE`/`MERGE` target pattern
/// included, whose WriteTarget payload the Read filter skips by design).
///
/// The sink is typed and ordered: a [`BTreeSet`] of [`SmallName`], so a
/// caller reads names in the one deterministic (text) order and never
/// re-parses a `String` back into a name.
pub fn exists_outer_vars(query: &Query, out: &mut BTreeSet<SmallName>) {
    // Both walk callbacks feed the one collection; the `RefCell` is what
    // lets two closures share it (the borrows never overlap: each call
    // inserts and returns).
    let mentioned = RefCell::new(HashSet::new());
    walk_query_with_roles(
        query,
        &mut |clause| {
            // The patterns the clause carries (the one clause→patterns
            // selection) and a `CALL (vars) { }` scope clause's import list —
            // a read of the enclosing row the body may reach only through
            // the import (`COUNT { CALL (n) { RETURN 1 AS q } RETURN q }`
            // mentions `n` nowhere else, REL8-2028).
            let mut names = mentioned.borrow_mut();
            for path in clause_patterns(clause) {
                path_pattern_mentions(path, &mut names);
            }
            if let Clause::CallSubquery {
                scope: CallScope::Vars(vars),
                ..
            } = clause
            {
                names.extend(vars.iter().map(SmallName::to_string));
            }
        },
        &mut |expr, role| {
            if matches!(role, ExprRole::Read) {
                expr_vars(expr, &mut mentioned.borrow_mut());
            }
        },
    );
    out.extend(
        mentioned
            .into_inner()
            .iter()
            .map(|name| SmallName::from_name(name)),
    );
}

/// The names a subquery body **correlates** on: every name it reads or
/// mentions ([`exists_outer_vars`]) minus the names its own patterns bind
/// ([`pattern_anchor_variables`] per [`clause_patterns`]) — the one IR fact
/// behind a caller that must hand a body's enclosing row the columns it
/// reads without pre-binding what it binds for itself (an aggregating
/// projection's seed; REL8-2023 issue 64).
pub fn correlated_reads(query: &Query, out: &mut HashSet<String>) {
    let mut reads = BTreeSet::new();
    exists_outer_vars(query, &mut reads);
    let mut bound = HashSet::new();
    walk_query_with_roles(
        query,
        &mut |clause| {
            for path in clause_patterns(clause) {
                bound.extend(
                    pattern_anchor_variables(path)
                        .into_iter()
                        .map(|n| n.to_string()),
                );
            }
        },
        &mut |_, _| {},
    );
    out.extend(
        reads
            .into_iter()
            .map(|name| name.to_string())
            .filter(|name| !bound.contains(name)),
    );
}
