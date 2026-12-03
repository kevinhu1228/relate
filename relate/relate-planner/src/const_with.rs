//! Leading constant-`WITH` propagation and elision.
//!
//! When a top-level entering-row-free query part opens with a plain
//! `WITH <const> AS <var>, …` (no `DISTINCT`, `GROUP BY`, `WHERE`, `ORDER BY`,
//! `SKIP`, or `LIMIT`), every bound variable has a single row-invariant value.
//! Substituting those constants into the downstream clauses and eliding the
//! leading `WITH` exposes concrete literals and parameters to `PatternStats`,
//! `hoist_match_inline_where`, `fold_where`, `order_patterns`, and
//! `plan_match_strategies` (unlocking `WcojIntersect` and `MorselPipeline`).
//!
//! Runs after bind/validation (`validate_query_with_env`) and only on the
//! first stage's top-level `query.parts` — never on `NEXT` stages, `CALL`
//! subqueries, `WHEN`/`ELSE` branches, or `EXISTS`/`COUNT`/`COLLECT`
//! subqueries.

use std::collections::{BTreeSet, HashMap, HashSet};

use relate_ir::{
    ChildScope, Clause, Expr, MapProjectionItem, PathPattern, Projection, Query, UnaryOp,
    WithOrigin,
};
use relate_names::SmallName;

use crate::rewrite_exprs::{self, ClauseRewriter};

/// Maximum AST node count of a single constant expression in a leading `WITH`.
pub(crate) const MAX_CONST_EXPR_NODES: usize = 64;

/// Maximum cumulative AST nodes substituted across one query part.
pub(crate) const MAX_TOTAL_SUBST_NODES: usize = 1024;

#[derive(Clone)]
struct ConstBinding {
    expr: Expr,
    nodes: usize,
}

#[derive(Default)]
struct SubstState {
    substituted: HashSet<SmallName>,
    total_nodes: usize,
}

impl SubstState {
    fn record(&mut self, name: &SmallName, binding: &ConstBinding) -> Option<Expr> {
        self.total_nodes = self.total_nodes.saturating_add(binding.nodes);
        if self.total_nodes > MAX_TOTAL_SUBST_NODES {
            return None;
        }
        self.substituted.insert(name.clone());
        Some(binding.expr.clone())
    }
}

/// Propagate and elide a leading constant `WITH` clause on one top-level
/// entering-row-free clause list. Leaves `clauses` untouched whenever any
/// eligibility or preservation guard declines.
pub(crate) fn propagate_and_elide_leading_const_with(clauses: &mut Vec<Clause>) {
    if clauses.len() < 2 {
        return;
    }
    let Some((mut active, param_bindings)) = extract_leading_const_with(&clauses[0]) else {
        return;
    };

    let mut rewritten = clauses[1..].to_vec();
    let mut state = SubstState::default();

    for clause in &mut rewritten {
        if active.is_empty() {
            break;
        }
        if !rewrite_clause(clause, &mut active, &mut state) {
            return;
        }
    }

    // Preserve `plan_parameter_names` / `plan_missing_parameters`: if any
    // leading binding carried a `$param` that was never substituted downstream,
    // eliding the `WITH` would silently drop that parameter from the plan.
    if param_bindings
        .iter()
        .any(|name| !state.substituted.contains(name))
    {
        return;
    }

    *clauses = rewritten;
}

/// Extract `(bindings, param_bindings)` if `clause` is an eligible leading
/// constant `WITH`.
fn extract_leading_const_with(
    clause: &Clause,
) -> Option<(HashMap<SmallName, ConstBinding>, HashSet<SmallName>)> {
    let Clause::With {
        distinct: false,
        group_by: None,
        items,
        order,
        skip: None,
        limit: None,
        where_clause: None,
        origin: WithOrigin::Explicit,
    } = clause
    else {
        return None;
    };
    if items.is_empty() || !order.is_empty() {
        return None;
    }

    let mut bindings = HashMap::with_capacity(items.len());
    let mut param_bindings = HashSet::new();
    for item in items {
        let alias = item.alias.as_ref()?;
        let nodes = const_expr_size(&item.expr)?;
        if item
            .expr
            .any(&mut |expr| matches!(expr, Expr::Parameter(_)))
        {
            param_bindings.insert(alias.clone());
        }
        let binding = ConstBinding {
            expr: item.expr.clone(),
            nodes,
        };
        if bindings.insert(alias.clone(), binding).is_some() {
            return None;
        }
    }
    Some((bindings, param_bindings))
}

/// AST node count of a pure row-invariant constant, or `None` if `expr` is
/// not a pure constant or exceeds [`MAX_CONST_EXPR_NODES`].
///
/// Pure constants are [`Expr::is_seek_const`] literals/parameters, signed
/// numeric literals (`+1`, `-1`, `-3.5`), and list/map literals recursively
/// composed solely of pure constants.
fn const_expr_size(expr: &Expr) -> Option<usize> {
    if expr.is_seek_const() {
        return Some(1);
    }
    match expr {
        Expr::Unary {
            op: UnaryOp::Plus | UnaryOp::Minus,
            expr: inner,
        } if matches!(inner.as_ref(), Expr::Int(_) | Expr::Float(_)) => Some(2),
        Expr::List(items) => sum_const_sizes(items.iter()),
        Expr::Map(entries) => sum_const_sizes(entries.iter().map(|(_, value)| value)),
        _ => None,
    }
}

/// Accumulate the AST node size of a container (`List` or `Map`) plus its
/// children, returning `None` if any child is non-constant or the running
/// total exceeds [`MAX_CONST_EXPR_NODES`].
fn sum_const_sizes<'a>(items: impl Iterator<Item = &'a Expr>) -> Option<usize> {
    let mut total = 1usize;
    for item in items {
        total = total.checked_add(const_expr_size(item)?)?;
        if total > MAX_CONST_EXPR_NODES {
            return None;
        }
    }
    Some(total)
}

struct ConstRewriter<'a> {
    active: &'a HashMap<SmallName, ConstBinding>,
    state: &'a mut SubstState,
}

impl ClauseRewriter for ConstRewriter<'_> {
    fn name_conflicts(&self, name: &SmallName) -> bool {
        self.active.contains_key(name)
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> bool {
        subst_expr_in_place(expr, self.active, self.state)
    }
}

/// Substitute `active` constants into one downstream clause. Returns `false`
/// to decline the whole rewrite without mutating the original clause list.
fn rewrite_clause(
    clause: &mut Clause,
    active: &mut HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    match clause {
        Clause::With {
            group_by,
            items,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            // Wildcard carries the elided names forward; unaliased items or
            // post-projection ORDER BY / WHERE / SKIP / LIMIT referencing an
            // active variable decline cleanly.
            if order
                .iter()
                .any(|item| expr_mentions_active(&item.expr, active))
                || skip
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
                || limit
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
                || where_clause
                    .as_ref()
                    .is_some_and(|expr| expr_mentions_active(expr, active))
                || !subst_projection(items, group_by, active, state)
            {
                return false;
            }
            // A non-wildcard WITH replaces the entire scope: every leading
            // constant is now either dropped or re-bound by this WITH.
            active.clear();
            true
        }
        Clause::Return {
            group_by,
            items,
            order,
            skip,
            limit,
            ..
        } => {
            let return_names: HashSet<String> = items
                .iter()
                .enumerate()
                .map(|(index, item)| item.output_name(index))
                .collect();
            if !subst_projection(items, group_by, active, state)
                || !subst_opt_expr(skip, active, state)
                || !subst_opt_expr(limit, active, state)
            {
                return false;
            }
            if !order.is_empty() {
                // `RETURN a.x AS r ORDER BY r` resolves `r` to the projected
                // alias, not the leading WITH binding.
                let order_active: HashMap<SmallName, ConstBinding> = active
                    .iter()
                    .filter(|(name, _)| !name.with_str(|text| return_names.contains(text)))
                    .map(|(name, binding)| (name.clone(), binding.clone()))
                    .collect();
                if !order
                    .iter_mut()
                    .all(|item| subst_expr_in_place(&mut item.expr, &order_active, state))
                {
                    return false;
                }
            }
            active.clear();
            true
        }
        other => {
            let mut rewriter = ConstRewriter { active, state };
            rewrite_exprs::rewrite_non_projection_clause(other, &mut rewriter)
        }
    }
}

/// Guard and substitute the projection list and optional `GROUP BY` keys of a
/// `WITH` or `RETURN` clause. Declines on projection wildcards (`*`) or any
/// unaliased item referencing an active variable (preserving output column
/// names).
fn subst_projection(
    items: &mut [Projection],
    group_by: &mut Option<Vec<Expr>>,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star))
        || items
            .iter()
            .any(|item| item.alias.is_none() && expr_mentions_active(&item.expr, active))
    {
        return false;
    }
    items
        .iter_mut()
        .all(|item| subst_expr_in_place(&mut item.expr, active, state))
        && group_by
            .as_deref_mut()
            .is_none_or(|keys| subst_expr_slice(keys, active, state))
}

fn subst_expr_in_place(
    expr: &mut Expr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    let Some(next) = subst_expr(expr, active, state) else {
        return false;
    };
    *expr = next;
    true
}

fn subst_opt_expr(
    expr: &mut Option<Expr>,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    rewrite_exprs::rewrite_opt_expr(expr, &mut |e| subst_expr_in_place(e, active, state))
}

fn subst_expr_slice(
    exprs: &mut [Expr],
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> bool {
    rewrite_exprs::rewrite_expr_slice(exprs, &mut |e| subst_expr_in_place(e, active, state))
}

/// Whether `pattern` declares any node, relationship, path, or subpath
/// variable matching a name in `active` (checking both compact and GPM views).
fn pattern_binds_any(pattern: &PathPattern, active: &HashMap<SmallName, ConstBinding>) -> bool {
    relate_ir::pattern_anchor_variables(pattern)
        .iter()
        .any(|name| active.contains_key(name))
}

fn subst_path_clone(
    path: &PathPattern,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> Option<PathPattern> {
    if pattern_binds_any(path, active) {
        return None;
    }
    let mut cloned = path.clone();
    rewrite_exprs::rewrite_pattern_exprs(&mut cloned, &mut |e| {
        subst_expr_in_place(e, active, state)
    })
    .then_some(cloned)
}

/// Scope-respecting expression substitution. Delegates identifier-binding and
/// ordinary expression variants to [`relate_ir::try_map_scope_children`] so
/// bound-identifier classification lives in one place in `relate-ir`.
fn subst_expr(
    expr: &Expr,
    active: &HashMap<SmallName, ConstBinding>,
    state: &mut SubstState,
) -> Option<Expr> {
    if active.is_empty() {
        return Some(expr.clone());
    }
    match expr {
        Expr::Variable(name) => match active.get(name) {
            Some(binding) => state.record(name, binding),
            None => Some(expr.clone()),
        },
        Expr::MapProjection { expr, items } => {
            let expr = Box::new(subst_expr(expr, active, state)?);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { key, value } => {
                        out.push(MapProjectionItem::KeyValue {
                            key: key.clone(),
                            value: subst_expr(value, active, state)?,
                        });
                    }
                    MapProjectionItem::Variable { name } => match active.get(name) {
                        Some(binding) => out.push(MapProjectionItem::KeyValue {
                            key: name.clone(),
                            value: state.record(name, binding)?,
                        }),
                        None => out.push(MapProjectionItem::Variable { name: name.clone() }),
                    },
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {
                        out.push(item.clone());
                    }
                }
            }
            Some(Expr::MapProjection { expr, items: out })
        }
        Expr::PatternPred { path } => Some(Expr::PatternPred {
            path: subst_path_clone(path, active, state)?,
        }),
        Expr::ShortestPath { all, path } => Some(Expr::ShortestPath {
            all: *all,
            path: subst_path_clone(path, active, state)?,
        }),
        Expr::ExistsSubquery { query }
        | Expr::CountSubquery { query }
        | Expr::CollectSubquery { query, .. } => {
            if subquery_mentions_active_or_star(query, active) {
                return None;
            }
            Some(expr.clone())
        }
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in const_with::subst_expr: {other:?}"
            );
            relate_ir::try_map_scope_children(other, &mut |child, scope| {
                match scope {
                    ChildScope::Enclosing => subst_expr(child, active, state),
                    ChildScope::Element(bound) => {
                        let inner = without_bindings(active, &bound);
                        subst_expr(child, &inner, state)
                    }
                }
                .ok_or(())
            })
            .ok()
        }
    }
}

fn without_bindings<'a>(
    active: &HashMap<SmallName, ConstBinding>,
    bound: impl IntoIterator<Item = &'a SmallName>,
) -> HashMap<SmallName, ConstBinding> {
    let mut inner = active.clone();
    for name in bound {
        inner.remove(name);
    }
    inner
}

fn expr_mentions_active(expr: &Expr, active: &HashMap<SmallName, ConstBinding>) -> bool {
    !relate_ir::all_vars_satisfy(expr, |var| !active.keys().any(|key| key == var))
}

fn subquery_mentions_active_or_star(
    query: &Query,
    active: &HashMap<SmallName, ConstBinding>,
) -> bool {
    let mut has_star = false;
    relate_ir::walk_query(query, &mut |_| {}, &mut |expr| {
        if matches!(expr, Expr::Star) {
            has_star = true;
        }
    });
    if has_star {
        return true;
    }
    let mut vars = BTreeSet::new();
    relate_ir::exists_outer_vars(query, &mut vars);
    vars.iter().any(|var| active.contains_key(var))
}

#[cfg(test)]
#[path = "const_with_tests.rs"]
mod tests;
