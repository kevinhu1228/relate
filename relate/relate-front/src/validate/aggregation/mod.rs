//! Aggregation semantics: nested aggregation, non-constant arguments,
//! single-input aggregate arity (LABS-276), grouping-key ambiguity in
//! mixed expressions, ORDER BY aggregation rules, and aggregation in the
//! expression positions that cannot aggregate.
//!
//! The family is split by concern:
//!
//! - [`order_by`]: ORDER BY aggregation rules
//!   ([`validate_order_by_aggregation`]).
//! - [`non_aggregating`]: aggregation rejected in the non-aggregating
//!   positions — comprehension projections/filters, quantifier predicates,
//!   `reduce()` steps, `UNWIND` sources and `WHEN` predicates
//!   ([`validate_expression_slots`] /
//!   [`validate_clause_slots`]).
//! - [`ambiguity`]: RETURN/WITH grouping-key ambiguity in mixed expressions
//!   (`is_ambiguous_aggregation` and the shared grouping-key variable set).
//!
//! This root holds the scope-tracking driver
//! ([`validate_aggregation_semantics`]), the grouping-key extraction
//! ([`grouping_key_exprs`]), the root-level per-call checks (nested
//! aggregation, non-constant arguments, and single-input arity — all
//! riding the shared [`check_agg_calls`] scaffold), and the shared
//! expression helpers the concerns build on.

use crate::ident_hash::IdentHashSet;
use relate_names::SmallName;

use relate_error::{EngineError, ErrorKind};
use relate_ir::AggregateArity;
use relate_parser::{
    Clause, Expr, FunctionCallExpr, GroupBySpec, OrderByItem, ReturnItem, Statement,
};

use crate::agg::contains_aggregation;
use crate::ast::collect::collect_expr_variables;
use crate::ast::naming::effective_expr;
use crate::ast::tree::{unparen, var_property, walk_expr_with, SubqueryDescent};

use crate::agg::SINGLE_INPUT_AGGREGATES;

mod ambiguity;
mod non_aggregating;
mod order_by;

use self::ambiguity::{is_ambiguous_aggregation, GroupingKeys};

pub use self::non_aggregating::{validate_clause_slots, validate_expression_slots};
pub use self::order_by::validate_order_by_aggregation;

/// Check if a function name is an aggregation function.
fn is_aggregation_fn(name: &str) -> bool {
    crate::agg::is_aggregate_name(name)
}

/// Check if an expression is a direct aggregation call (not nested inside another expression).
fn is_direct_aggregation(expr: &Expr) -> bool {
    match expr {
        Expr::CountStar => true,
        Expr::FunctionCall(fc) => fc.name.with_str(is_aggregation_fn),
        _ => false,
    }
}

/// The child-descent vocabulary the aggregation walks in this module agree
/// on (F-4-1): Binary/Comparison operands, Unary/Paren inner expressions,
/// Property *values*, and StringInterp embeds — expressed as a
/// [`walk_expr_with`] edge filter mirroring `contains_aggregation`, not a
/// second hand-rolled recursion. Function-call arguments are *not* part of
/// the vocabulary: the checks that ride this filter treat a non-aggregating
/// call's arguments as opaque (the historical verdict — e.g. nested
/// aggregation hidden inside `sin(...)` is not re-checked there) and
/// consume an aggregating call's arguments through their own per-argument
/// predicate instead of walking them.
fn agg_enter_child(parent: &Expr, child: &Expr) -> bool {
    match parent {
        Expr::Binary(_) | Expr::Comparison(_) | Expr::Unary(_) | Expr::Paren(_) => true,
        // A dynamic property key (`n[<expr>]`) is not descended into; the
        // static value side always is.
        Expr::Property(p) => std::ptr::eq(child, &p.expr),
        // The walker only offers the Interp embeds as children.
        Expr::StringInterp(_) => true,
        _ => false,
    }
}

/// The one per-aggregation-call guard scaffold (F-4-5/F-4-6/F-4-8): at an
/// aggregating function call (a node of the shared walker's visit, the
/// walker owning the recursion), `pred` judges the call itself — its
/// error propagates. The walker's edge filter ([`agg_enter_child`]) never
/// descends into function-call arguments: an aggregating call's arguments
/// are consumed by `pred`, and a non-aggregating call's arguments were
/// opaque to the historical hand-rolled recursion. Every root-level
/// aggregation check rides this single walk.
fn check_agg_calls(
    expr: &Expr,
    mut pred: impl FnMut(&FunctionCallExpr) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let mut visit = |node: &Expr| {
        if let Expr::FunctionCall(fc) = node {
            if fc.name.with_str(is_aggregation_fn) {
                pred(fc)?;
            }
        }
        Ok(())
    };
    walk_expr_with(expr, &mut visit, agg_enter_child, SubqueryDescent::Opaque)
}

/// The per-argument adapter of [`check_agg_calls`]: every argument of an
/// aggregating call must fail `pred` — one that satisfies it raises the
/// `kind`/`msg` semantic error.
fn check_agg_args(
    expr: &Expr,
    pred: impl Fn(&Expr) -> bool,
    kind: ErrorKind,
    msg: &str,
) -> Result<(), EngineError> {
    check_agg_calls(expr, |fc| {
        if fc.args.iter().any(&pred) {
            Err(EngineError::semantic(kind, msg.to_string()))
        } else {
            Ok(())
        }
    })
}

/// Check for nested aggregation: aggregation calls inside arguments of aggregation functions.
/// e.g., count(count(*)) should raise NestedAggregation.
fn check_nested_aggregation(expr: &Expr) -> Result<(), EngineError> {
    check_agg_args(
        expr,
        contains_aggregation,
        ErrorKind::NestedAggregation,
        "aggregation functions cannot be nested",
    )
}

/// Check for non-constant expressions inside aggregation function args.
/// e.g., count(rand()) should raise NonConstantExpression.
fn check_non_constant_in_aggregation(expr: &Expr) -> Result<(), EngineError> {
    check_agg_args(
        expr,
        contains_non_deterministic,
        ErrorKind::NonConstantExpression,
        "non-constant expression used inside aggregation",
    )
}

/// The one front-channel construction of the single-input arity
/// rejection (ADR-0217/ADR-0225): the same kind and clause
/// [`AggregateArity::rejection`] spells for the executor's `agg_eval`
/// backstop, with the kind in [`EngineError`]'s typed slot instead of
/// inline — `Display` prefixes it, so both channels render the same
/// text. The clause is restated here (not derived from `rejection`)
/// only because the contract exposes it kind-inlined for the
/// core-`Error` channel; the
/// `front_arity_rejection_matches_the_ir_contract_text` test fails if
/// either spelling drifts.
fn arity_rejection(name: &str, got: usize) -> EngineError {
    EngineError::semantic(
        ErrorKind::InvalidNumberOfArguments,
        format!("{name}(input) requires exactly one argument, got {got}"),
    )
}

/// Check the arity of single-input aggregation calls (LABS-276): any
/// aggregate in [`SINGLE_INPUT_AGGREGATES`] with an arity other than the
/// class contract's is a semantic `InvalidNumberOfArguments` error (Neo4j
/// 42I13 shape: it names the function and its signature) instead of
/// silently aggregating the constant 1 per row. Rides the shared
/// [`check_agg_calls`] scaffold — the same walk and reach as the other
/// aggregation checks. Membership, required count, and rejection text
/// all come from the one `relate-ir` contract (ADR-0217) the
/// executor's backstop enforces: `count` stays out (the parser's keyword
/// path already guarantees its arity) and the percentiles keep their own
/// two-argument call-site check — exactly the split
/// [`SINGLE_INPUT_AGGREGATES`] derives from the contract.
fn check_aggregate_arity(expr: &Expr) -> Result<(), EngineError> {
    check_agg_calls(expr, |fc| {
        let canonical = fc
            .name
            .with_str(|n| crate::agg::canonical_agg_name(&n.to_ascii_lowercase()).to_string());
        if SINGLE_INPUT_AGGREGATES.contains(&canonical.as_str())
            && fc.args.len() != AggregateArity::SingleInput.required()
        {
            return Err(fc.name.with_str(|n| arity_rejection(n, fc.args.len())));
        }
        Ok(())
    })
}

/// The RETURN/WITH arity driver (LABS-276): the item expressions, the
/// clause's grouping-key expressions (explicit GROUP BY keys when
/// present, the inferred non-aggregating items otherwise — both already
/// computed by the caller for the item checks), and the ORDER BY
/// expressions of one projection clause all pass through
/// [`check_aggregate_arity`].
fn check_clause_aggregate_arity(
    items: &[ReturnItem],
    key_exprs: &[&Expr],
    order_by: &[OrderByItem],
) -> Result<(), EngineError> {
    items
        .iter()
        .map(|item| &item.expr)
        .chain(key_exprs.iter().copied())
        .chain(order_by.iter().map(|ob| &ob.expr))
        .try_for_each(check_aggregate_arity)
}

/// Check if an expression contains a non-deterministic function call like
/// rand(). Rides the shared walker with an edge filter that reproduces the
/// historical reach exactly: any function call's arguments, plus the
/// module's [`agg_enter_child`] vocabulary — everything else (subscripts,
/// list literals, comprehensions, …) hides its contents from this check,
/// as it always has. `pub(super)`: the CALL subquery's `DISJOINT BY` keys
/// reuse it (CIP-260 determinism rule).
pub(super) fn contains_non_deterministic(expr: &Expr) -> bool {
    let mut found = false;
    let mut visit = |node: &Expr| {
        found |= matches!(node, Expr::FunctionCall(fc)
            if matches!(fc.name.with_str(str::to_lowercase).as_str(), "rand" | "randomuuid"));
        Ok(())
    };
    // Delta over [`agg_enter_child`]: this check also descends into any
    // function call's arguments; everything else is the shared vocabulary.
    let enter_child = |parent: &Expr, child: &Expr| match parent {
        Expr::FunctionCall(_) => true,
        _ => agg_enter_child(parent, child),
    };
    // Infallible here: the visitor never fails, and every caller runs after
    // the whole-tree depth cap, so the walker's own cap cannot fire on
    // these trees (the hand-rolled recursion would have overflowed instead).
    let result = walk_expr_with(expr, &mut visit, enter_child, SubqueryDescent::Opaque);
    debug_assert!(
        result.is_ok(),
        "contains_non_deterministic walked a tree that already passed the depth cap"
    );
    found
}

/// Collect variables from the non-aggregation parts of an expression.
/// This collects variables that appear outside of aggregation function calls.
/// Rides the shared walker: an aggregating call's whole subtree is skipped
/// (its arguments are aggregation inputs), a non-aggregating call's
/// arguments are walked, and a subscript contributes its postfix base and
/// static index but not its slice bounds.
fn collect_non_agg_variables(expr: &Expr, vars: &mut IdentHashSet<SmallName>) {
    let mut visit = |node: &Expr| {
        if let Expr::Variable(v) = node {
            vars.insert(v.clone());
        }
        Ok(())
    };
    // Deltas over [`agg_enter_child`] (the fn doc above gives the
    // semantics of each).
    let enter_child = |parent: &Expr, child: &Expr| match parent {
        Expr::FunctionCall(fc) => !fc.name.with_str(is_aggregation_fn),
        Expr::Subscript(s) => {
            std::ptr::eq(child, &s.expr) || s.index.as_ref().is_some_and(|i| std::ptr::eq(child, i))
        }
        _ => agg_enter_child(parent, child),
    };
    // Infallible for the same reason as `contains_non_deterministic`.
    let result = walk_expr_with(expr, &mut visit, enter_child, SubqueryDescent::Opaque);
    debug_assert!(
        result.is_ok(),
        "collect_non_agg_variables walked a tree that already passed the depth cap"
    );
}

/// The one "is this expression verbatim one of the clause's projected
/// items" predicate. The ORDER BY restated-projection exemptions
/// (`RETURN DISTINCT length(p) ORDER BY length(p)`, ReturnOrderBy6 [5]'s
/// `ORDER BY me.age + you.age + count(*)` beside that item) and the
/// grouping-key ambiguity check all decide this same fact, so they ask it
/// here instead of re-spelling the comparison.
///
/// Redundant parens are transparent on both sides, through the one
/// paren-transparency home ([`effective_expr`], LABS-1615/1616): the
/// projection item `(n.p1)` and the restatement `n.p1` are the same
/// column, exactly as Neo4j's paren-free AST sees them — and no paren
/// spelling invents or loses a column.
///
/// The `RETURN *` / `WITH *` (and the `ALL` spelling) item projects the
/// incoming scope rather than an expression — its `Expr::Star` is a
/// marker, never a value being compared — so it never answers the item
/// question. Deciding that here keeps every caller star-agnostic.
fn is_projected_item(items: &[ReturnItem], expr: &Expr) -> bool {
    let expr = unparen(expr);
    items
        .iter()
        .any(|item| !item.all && effective_expr(item) == expr)
}

/// The one construction of the grouping-key ambiguity rejection: the
/// projection-item check and the WITH ORDER BY check judge the same
/// policy on different expression sets, so the error they raise is
/// built once (LABS-295: two inline copies spelled the clause
/// independently).
fn ambiguous_aggregation_error() -> EngineError {
    EngineError::semantic(
        ErrorKind::AmbiguousAggregationExpression,
        "expression contains both aggregation and non-grouped variables".to_string(),
    )
}

/// The per-item checks RETURN and WITH share (F-1-9): nested aggregation,
/// non-constant aggregation arguments, and grouping-key ambiguity in
/// mixed expressions.
fn check_projection_items(
    items: &[ReturnItem],
    grouping_key_exprs: &[&Expr],
) -> Result<(), EngineError> {
    let keys = GroupingKeys::new(grouping_key_exprs);
    for item in items {
        check_nested_aggregation(&item.expr)?;
        check_non_constant_in_aggregation(&item.expr)?;

        // Ambiguous aggregation: the variable-coverage gate
        // (`is_ambiguous_aggregation`); the leaf-shape discipline over the
        // covered variables is the planner's (`check_item_grouping`).
        if is_ambiguous_aggregation(&item.expr, &keys) {
            return Err(ambiguous_aggregation_error());
        }
    }
    Ok(())
}

/// A projection clause (`RETURN`/`WITH`) as one value: the parts every
/// projection check consumes. The one extraction — the scope driver and
/// the ORDER BY battery both consume it (AGENTS.md
/// one-canonical-helper-per-policy).
struct ProjectionParts<'a> {
    items: &'a [ReturnItem],
    group_by: Option<&'a GroupBySpec>,
    order_by: &'a [OrderByItem],
    /// The WITH clause's `WHERE` subclause (a RETURN has none): a DISTINCT
    /// or aggregating WITH re-evaluates it over the projected row
    /// ([`order_by::check_projection_subclauses`]).
    where_expr: Option<&'a Expr>,
    distinct: bool,
}

/// The projection parts of a clause, or `None` for a non-projection clause.
fn projection_parts(clause: &Clause) -> Option<ProjectionParts<'_>> {
    match clause {
        Clause::Return(rc) => Some(ProjectionParts {
            items: &rc.items,
            group_by: rc.group_by.as_ref(),
            order_by: &rc.order_by,
            where_expr: None,
            distinct: rc.distinct,
        }),
        Clause::With(wc) => Some(ProjectionParts {
            items: &wc.items,
            group_by: wc.group_by.as_ref(),
            order_by: &wc.order_by,
            where_expr: wc.where_expr.as_ref(),
            distinct: wc.distinct,
        }),
        _ => None,
    }
}

/// Validate aggregation semantics across RETURN and WITH clauses.
/// Checks for:
/// - Nested aggregation (count(count(*)))
/// - Non-constant expressions in aggregation (count(rand()))
/// - Ambiguous aggregation expressions (non-grouped variables mixed with aggregation)
/// - Aggregation in ORDER BY when clause has no aggregation is owned by
///   the battery's validate_order_by_aggregation, which runs before this
///   validator (one owner for that policy)
/// - Undefined variables in ORDER BY aggregation expressions
///
pub fn validate_aggregation_semantics(stmt: &Statement) -> Result<(), EngineError> {
    let mut scope: IdentHashSet<SmallName> = IdentHashSet::default();

    for clause in &stmt.clauses {
        // Both projection kinds run one check sequence (LABS-665) over the
        // incoming scope: the item checks, then the clause-level ORDER BY
        // policy.
        if let Some(parts) = projection_parts(clause) {
            check_grouping_element_aliases(parts.group_by, parts.items)?;
            // Collect grouping key expressions once for the clause
            // (explicit GROUP BY keys when present, otherwise the
            // non-aggregation items); the item checks and the ORDER BY
            // check share them.
            let grouping_key_exprs = grouping_key_exprs(parts.group_by, parts.items);
            check_projection_items(parts.items, &grouping_key_exprs)?;
            check_clause_aggregate_arity(parts.items, &grouping_key_exprs, parts.order_by)?;

            // No local no-aggregation ORDER BY re-check: the battery's
            // validate_order_by_aggregation (which runs at validate
            // time, before lowering calls this validator, lower/mod.rs)
            // already rejects it with the identical predicate —
            // including the DISTINCT and explicit GROUP BY exemptions
            // (ADR-0453) — one owner for the policy.
            order_by::check_projection_subclauses(&parts, &grouping_key_exprs, &scope)?;
        }
        // Every clause advances the scope through the one scope-lifecycle
        // fold (LABS-518) — the same canonical WITH star rule every other
        // scope walk applies (a `*` item carries the incoming scope
        // through and every explicit item lands), with a RETURN
        // introducing nothing (a no-op advance). Every binding kind joins
        // the scope exactly like every other: a CALL-procedure's yields,
        // a MERGE's pattern variables, a `CALL { }` subquery's exports.
        // This scope is what a DISTINCT/aggregating projection's
        // subclause checks resolve a `*` item against, so a clause kind
        // the fold drops made `WITH DISTINCT * WHERE <binding>` fail with
        // `variable not defined` while its MATCH-sourced twin passed.
        crate::call_scope::advance_scope(&mut scope, clause);
    }
    Ok(())
}

/// The family's shared test entry: parse and run the full driver — the
/// level the ORDER BY policies are judged at (the battery-only level is
/// each concern module's own helper).
#[cfg(test)]
fn validate_semantics(query: &str) -> Result<(), EngineError> {
    let stmt = relate_parser::parse(query).unwrap();
    validate_aggregation_semantics(&stmt)
}

/// The grouping-key expressions of a projection clause (`WITH`/`RETURN`).
///
/// With an explicit `<group by clause>` the keys are those written by the
/// user: `GROUP BY ALL` means every non-aggregating item, `GROUP BY ()` means
/// none, and `GROUP BY <expr>...` means exactly those expressions. An
/// explicit key that is a bare variable matching a projection alias resolves
/// to that item's expression (the same rule the lowering applies). A
/// property of a *self-shadowing* alias (`a.p AS a` + `GROUP BY a.p`) stays
/// pre-resolution here; only the lowering rewrites it to `(a.p).p`
/// ([`alias_shadows_its_own_base`], `lower::lower_group_by`), because the
/// rewrite builds a new expression and these keys are borrowed. Without a
/// `GROUP BY` subclause the keys are inferred from the non-aggregating items.
/// Borrowed, not owned: every caller immediately re-borrows the result
/// (round-3 review — the owned version deep-cloned each key expression).
fn grouping_key_exprs<'a>(
    group_by: Option<&'a GroupBySpec>,
    items: &'a [relate_parser::ReturnItem],
) -> Vec<&'a Expr> {
    match group_by {
        None | Some(GroupBySpec::All) => non_aggregating(items).map(|i| &i.expr).collect(),
        Some(GroupBySpec::Empty) => Vec::new(),
        Some(GroupBySpec::Keys(keys)) => keys
            .iter()
            .map(|k| {
                // The key reads the paren-transparent form (LABS-1615):
                // `GROUP BY (a)` resolves through the alias exactly like
                // `GROUP BY a` — the same form the lowering's key
                // resolution (`lower_group_by`) and
                // `check_grouping_element_aliases` read, so both spellings
                // group identically.
                let k = unparen(k);
                match k {
                    Expr::Variable(name) => items
                        .iter()
                        .find(|i| is_aliased(i, name))
                        .map(|i| &i.expr)
                        .unwrap_or(k),
                    _ => k,
                }
            })
            .collect(),
    }
}

/// The projection items that do not aggregate — the one partition the
/// inferred grouping keys ([`grouping_key_exprs`]) and the alias
/// extension of the WITH ORDER BY check both derive from.
pub(crate) fn non_aggregating(items: &[ReturnItem]) -> impl Iterator<Item = &ReturnItem> {
    items.iter().filter(|i| !contains_aggregation(&i.expr))
}

/// The one alias-matching predicate the grouping-key resolutions share —
/// [`grouping_key_exprs`] here and `lower::lower_group_by` (the third
/// spelling this replaces): whether `item` is explicitly aliased `name`.
/// [`projection_item_expr`] below is the wider name→expression rule (it
/// also resolves a bare-variable item's own name) and spells that extra
/// condition once, on top of this predicate.
pub(crate) fn is_aliased(item: &ReturnItem, name: &SmallName) -> bool {
    item.alias.as_ref() == Some(name)
}

/// GBN1.5: the one grouping-element shape that resolves *through* a
/// projection-item alias — the alias names a property of the variable it
/// shadows (`a.p AS a`, so `GROUP BY a.p` means `(a.p).p`). Every other
/// element that references an alias with a property access is an invalid
/// grouping element (GBN1.6, GroupByAcceptance [47]/[49]/[80]).
pub(crate) fn alias_shadows_its_own_base(alias: &SmallName, item_expr: &Expr) -> bool {
    // The item side reads the paren-transparent form (LABS-1615): the
    // validation battery and the lowering's GBN shadow filter call this
    // one predicate and agree by construction — `RETURN (a.p) AS a` and
    // the base-parenthesized `RETURN (a).p AS a` shadow exactly like
    // `RETURN a.p AS a`. The shape is the one shared recognizer's
    // (`tree::var_property`, static key, paren-transparent base), so the
    // variable-base-and-static-key match lives nowhere else.
    var_property(item_expr).is_some_and(|(root, _)| root == alias)
}

/// Validate the grouping elements of an explicit `GROUP BY` key list that
/// reference a projection-item alias (GroupByAcceptance [47]/[49]/[80]):
/// a grouping element `alias.<property>` is only valid when the alias
/// shadows the variable it is a property of (GBN1.5); an alias of a
/// different variable is 42I80 — the element must be a simple variable
/// reference, so the key is whatever the aliased expression means.
fn check_grouping_element_aliases(
    group_by: Option<&GroupBySpec>,
    items: &[ReturnItem],
) -> Result<(), EngineError> {
    let Some(GroupBySpec::Keys(keys)) = group_by else {
        return Ok(());
    };
    for key in keys {
        // The key side reads the paren-transparent form (LABS-1615), the
        // same form the item side (projection_item_expr) resolves through:
        // `GROUP BY (a)` is the key `a`, judged like its unparenthesized
        // spelling — no paren spelling of a key loses the alias exemption.
        let key = unparen(key);
        // A bare variable naming an alias is the valid form (it resolves to
        // the item expression).
        if matches!(key, Expr::Variable(_)) {
            continue;
        }
        let mut key_vars = IdentHashSet::default();
        collect_expr_variables(key, &mut key_vars);
        // Sorted, not hash order: the error below names `base`, and the
        // reported alias must not follow the process-seeded hash order
        // (ADR-0505 §4; `SmallName`'s `Ord` is name-text order).
        let mut key_vars: Vec<SmallName> = key_vars.into_iter().collect();
        key_vars.sort_unstable();
        // The key's static-property shape does not vary with the base: it
        // is decided once above the base loop, and only `root == base`
        // varies per candidate.
        let key_property = var_property(key);
        for base in &key_vars {
            let Some(item_expr) = projection_item_expr(items, base) else {
                continue;
            };
            // GBN1.5: `a.p AS a` + `GROUP BY a.p` resolves through the
            // shadowing alias to `(a.p).p`; every other alias reference in a
            // grouping element is invalid (GBN1.6). The key's shape is the
            // one shared recognizer's (`tree::var_property`, static key,
            // paren-transparent base) — `GROUP BY (a).p` is the key `a.p`
            // (LABS-1615's base-paren spellings).
            if key_property.is_some_and(|(root, _)| root == base)
                && alias_shadows_its_own_base(base, item_expr)
            {
                continue;
            }
            return Err(EngineError::semantic(
                ErrorKind::InvalidAggregation,
                format!(
                    "invalid grouping element. The grouping element '{}' is not a valid \
                     grouping key. A grouping element that references the projection item \
                     alias `{base}` must be a simple variable reference",
                    // The one structural renderer, with this rejection's
                    // placeholder for a shape outside the grouping
                    // vocabulary.
                    crate::ast::structural_expr_text(key, "<grouping element>")
                ),
            ));
        }
    }
    Ok(())
}

/// The expression a projected name stands for: an explicit alias, or a
/// bare-variable item's own name (`RETURN a` projects the name `a` with the
/// expression `a`). Neo4j's 42I80 speaks of the "projection item alias",
/// which covers both spellings. The item side reads [`effective_expr`] —
/// paren-transparent (LABS-1615/1616), `RETURN (n)` projects the name `n`
/// with the expression `n` — and the returned expression is that same
/// normalized form, so a consumer never re-derives the unwrap: the GBN1.5
/// shadow check (`RETURN (a.p) AS a GROUP BY a.p`) sees the property
/// access through the parens like every other site.
fn projection_item_expr<'a>(items: &'a [ReturnItem], name: &SmallName) -> Option<&'a Expr> {
    items
        .iter()
        .find(|item| {
            is_aliased(item, name)
                || (item.alias.is_none()
                    && matches!(effective_expr(item), Expr::Variable(v) if v == name))
        })
        .map(effective_expr)
}

#[cfg(test)]
mod tests;
