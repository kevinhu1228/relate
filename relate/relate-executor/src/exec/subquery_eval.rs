//! The EXISTS/COUNT/COLLECT expression-subquery evaluators (the eval
//! layer's `crate::exec::eval_*_query` entry points, re-exported there):
//! the nested statement context, the LABS-193 existence probes, and the
//! three subquery engines.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_error::{ErrorKind, COUNT_UNION_MIX_MESSAGE, COUNT_UNION_OMITTED_MESSAGE};
use relate_ir::{part_concluding_clause, Clause, Query};
use relate_names::SmallName;

use super::call::execute_query_seeded;
use super::dispatch::run_nested_clauses;
use super::exists_probe;
use super::scope::nested_seed_row;
use crate::ctx::QueryCtx;
use crate::overlay::ExecGraph;
use crate::procedure_registry::call_is_write;
use crate::row::Row;

/// The one nested-body fold both expression-subquery engines read,
/// whichever shape the body is — the chain-vs-flat routing of
/// REL8-2028 spelled once, here: a `NEXT` chain is one pipeline judged
/// on its final stage's rows (the seeded statement engine's, never a
/// per-part fold), a flat body answers one clause-engine pass per part
/// (ADR-0395). `step` sees one row count — a chain's final stage's, or
/// one flat part's — and answers whether the body's answer is decided
/// (EXISTS stops at the first non-empty count; COUNT sums them all);
/// the fold returns whether `step` said done. The body-rows answer is
/// decided on the flat arm, once: a part's concluding result counts as
/// its rows — a `RETURN`'s, a catalog `SHOW`'s — except a part
/// concluding in a void call, which counts the driving rows the call
/// passed through (a lone void-call body its one unit row): the
/// terminal call's empty unit result is the statement-boundary fact,
/// never the body's rows.
fn fold_nested_body(
    graph: &ExecGraph<'_>,
    query: &Query,
    params: &BTreeMap<String, Value>,
    seed: &Row,
    qctx: QueryCtx<'_>,
    mut step: impl FnMut(usize) -> bool,
) -> Result<bool> {
    if query.next.is_some() {
        let result = execute_query_seeded(graph, query, params, vec![seed.clone()], qctx)?;
        return Ok(step(result.rows.len()));
    }
    for part in &query.parts {
        let (rows, last) =
            run_nested_clauses(graph, &part.clauses, params, vec![seed.clone()], qctx)?;
        let count = if part_concluding_clause(&part.clauses).is_void_call() {
            rows.len()
        } else {
            last.as_ref()
                .map(|result| result.rows.len())
                .unwrap_or(rows.len())
        };
        if step(count) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The one nested-body preparation the three expression-subquery engines
/// share: refuse a body that mutates the store (the planner's authored
/// message, the one admission all three evaluators read), strip the
/// enclosing clause engine's internal columns off the
/// seed row (the body's importing scope), rewrite the body so those
/// imports persist through its `WITH`s, and build the nested statement
/// context — a fresh context
/// per ADR-0344 phase 2 (no statement text: a `SHOW TRANSACTIONS` buried
/// in an expression subquery reports an empty `currentQuery`; the
/// version inherited from the enclosing statement per CIP-150 unless
/// the body carries its own preamble; the PROFILE facts never cross the
/// boundary, the clause engine running at the explicit `None` site).
/// The budget never rode the context (ADR-0395): every nested entry
/// ticks the view-owned counter at the engine entries, so a fresh
/// context cannot reset it.
///
/// The seed row is returned because the body must run on the stripped
/// row, not the caller's: a `__`-prefixed column left on it would be
/// imported as a persistent binding and read by the body's projection as
/// its own state (`nested_seed_row`).
///
/// An expression subquery imports the enclosing scope implicitly, and the
/// persistent-import rewrite is what keeps an imported name a grouping key
/// of an aggregating `WITH` (`Collect/Count/ExistsExpression` "Should not
/// use outer scope variables as grouping variables in aggregations
/// dependency": an emptied input must yield no rows, not the identity
/// row). A `CALL` subquery's explicit import is a different contract —
/// `call` carries it as a live scope, not as `WITH` items — so this
/// rewrite stays on the expression-subquery path only.
fn nested_body(
    graph: &ExecGraph<'_>,
    query: &Query,
    outer: &Row,
    path_shadow: Option<&SmallName>,
) -> Result<(Query, QueryCtx<'static>, Row)> {
    let mut seed = nested_seed_row(graph, outer);
    // A synthesized comprehension body's path variable shadows any outer
    // name of the same spelling for the body's whole scope (ADR-0685),
    // so the name is neither imported nor carried on the seed — the
    // body's own MATCH binds it, and every reference (a nested subquery's
    // included) resolves to that binding.
    if let Some(shadowed) = path_shadow {
        shadowed.with_str(|text| {
            seed.shift_remove(text);
        });
    }
    let imported: Vec<String> = seed.keys().cloned().collect();
    let query = relate_planner::query_with_persistent_imports(query, &imported);
    // The read-only composition rule for expression-subquery bodies is a
    // fact of the statement, not of one evaluator: the planner's one
    // admission battery — the `FINISH` refusal and the write fold, the
    // same `call_is_write` registry predicate the facade injects there —
    // is this seam's defense-in-depth spelling, message bodies and all,
    // so a hand-built IR body meets the identical refusal in every
    // evaluator (EXISTS/COUNT/COLLECT alike). One static check for the
    // whole body, before any probe or per-part fold: the battery's walk
    // covers every `NEXT` stage too.
    relate_planner::reject_subquery_expression_body(&query, &mut |name| {
        call_is_write(graph.base(), name)
    })?;
    let qctx = QueryCtx::new("");
    Ok((query, qctx, seed))
}

/// Existence fast path for [`eval_exists_query`]: the query-shape gate of
/// the LABS-193 probe family — one part, no UNION, no NEXT. The
/// clause-level ladder (the endpoint probe for a sole single-pattern
/// WHERE-less plain MATCH, then the depth-first walk) is owned by
/// `exists_probe::probe_multi_pattern_exists`; a body the ladder declines
/// returns `Ok(None)` and runs the engine.
fn exists_pattern_probe(
    graph: &ExecGraph<'_>,
    row: &Row,
    query: &Query,
    params: &BTreeMap<String, Value>,
) -> Result<Option<bool>> {
    if !query.is_single_flat_part() {
        return Ok(None);
    }
    exists_probe::probe_multi_pattern_exists(graph, row, &query.parts[0].clauses, params)
}

pub(crate) fn eval_exists_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
) -> Result<Value> {
    let (query, qctx, seed) = nested_body(graph, query, row, None)?;
    // LABS-193: a pattern-only body between row-bound nodes answers
    // existence without running the subquery engine — and never ticks
    // the budget (ADR-0395).
    if let Some(hit) = exists_pattern_probe(graph, &seed, &query, params)? {
        return Ok(Value::Bool(hit));
    }
    // Whichever shape the body is, existence is a non-empty row count
    // ([`fold_nested_body`] owns the chain-vs-flat routing).
    let hit = fold_nested_body(graph, &query, params, &seed, qctx, |count| count > 0)?;
    Ok(Value::Bool(hit))
}

/// Whether a UNION part explicitly projects a result: a direct trailing
/// `RETURN`, or a sole CIP-135 conditional part whose branch bodies do (a
/// conditional's own clause list carries no `Return`). The parser's
/// `branch_shape` owns the same classification for parsed text; this
/// is the executor's defense-in-depth spelling for callers that bypass it.
fn part_explicitly_returns(clauses: &[Clause]) -> bool {
    if let [Clause::Conditional {
        branches,
        else_query,
    }] = clauses
    {
        let inner = branches
            .first()
            .map(|(_, query)| query)
            .or(else_query.as_deref());
        return inner.is_some_and(|query| {
            query
                .parts
                .first()
                .is_some_and(|part| part_explicitly_returns(&part.clauses))
        });
    }
    matches!(clauses.last(), Some(Clause::Return { .. }))
}

/// The COUNT body's shape after its union-shape admission — the two
/// evaluation paths [`eval_count_query`] takes, each named by the shape
/// that selects it.
enum CountBodyShape {
    /// Every part omits its `RETURN`: the count is the body's row
    /// answer, whichever shape the body is ([`fold_nested_body`] owns
    /// the chain-vs-flat routing).
    OmittedReturn,
    /// Every part explicitly returns: the seeded statement engine's rows
    /// are the count.
    ExplicitReturn,
}

/// The one kind-prefixed construction of the union-shape rules' raises —
/// both arms of [`admit_count_union_shapes`] share it, so the
/// `<Kind>: <message>` composition and the
/// [`ErrorKind::DifferentColumnsInUnion`] name live once.
fn count_union_shape_error(message: &str) -> Error {
    Error::syntax(format!(
        "{}: {message}",
        ErrorKind::DifferentColumnsInUnion.as_str()
    ))
}

/// The COUNT body's one union-shape admission — the two statement-shape
/// rules over the parts' explicit-vs-omitted `RETURN` shapes
/// ([`part_explicitly_returns`]): some-but-not-all is the mix error, an
/// all-omitted body joined by a plain `UNION` (not `UNION ALL`) the
/// second. Both compositions are rejected before this per-row scan
/// ever runs for parsed text — the parser's COUNT-site check
/// (`check_subquery_union_consistency`) first, then the front's
/// validate battery (`validate_count_subquery_union_shapes`, the
/// statically decidable home of the rules); this is the executor's
/// defense-in-depth spelling for callers that bypass validation (a
/// hand-built query, a future front gap), raising the identical
/// messages. Answers the body's surviving shape.
fn admit_count_union_shapes(query: &Query) -> Result<CountBodyShape> {
    let explicit = query
        .parts
        .iter()
        .filter(|part| part_explicitly_returns(&part.clauses))
        .count();
    if explicit > 0 && explicit < query.parts.len() {
        return Err(count_union_shape_error(COUNT_UNION_MIX_MESSAGE));
    }
    if explicit == 0 {
        if query.union_all.iter().any(|all| !*all) {
            return Err(count_union_shape_error(COUNT_UNION_OMITTED_MESSAGE));
        }
        return Ok(CountBodyShape::OmittedReturn);
    }
    Ok(CountBodyShape::ExplicitReturn)
}

pub(crate) fn eval_count_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
) -> Result<Value> {
    let (query, qctx, seed) = nested_body(graph, query, row, None)?;
    match admit_count_union_shapes(&query)? {
        CountBodyShape::OmittedReturn => {
            let mut count = 0i64;
            fold_nested_body(graph, &query, params, &seed, qctx, |n| {
                count += n as i64;
                false
            })?;
            Ok(Value::Int(count))
        }
        CountBodyShape::ExplicitReturn => {
            let result = execute_query_seeded(graph, &query, params, vec![seed], qctx)?;
            Ok(Value::Int(result.rows.len() as i64))
        }
    }
}

pub(crate) fn eval_collect_query(
    graph: &ExecGraph<'_>,
    row: &Row,
    params: &BTreeMap<String, Value>,
    query: &Query,
    path_shadow: Option<&SmallName>,
) -> Result<Value> {
    let (query, qctx, seed) = nested_body(graph, query, row, path_shadow)?;
    let result = execute_query_seeded(graph, &query, params, vec![seed], qctx)?;
    if result.columns.len() != 1 {
        return Err(Error::syntax(
            "CollectExpressionMustReturnSingleColumn: COLLECT { } requires one column",
        ));
    }
    // ADR-0462: `COLLECT { … }` is a dynamic container construction — a
    // chained `WITH COLLECT { … } AS a` adds one level per clause and must
    // hit the checked seam like every other constructor.
    Value::checked_list(
        result
            .rows
            .into_iter()
            // The single-column guard above makes every row exactly one
            // value (the result columns' invariant) — a miss is internal
            // corruption, not a null to smuggle into the list.
            .map(|row| {
                row.into_iter()
                    .next()
                    .expect("QueryResult rows carry one value per column")
            })
            .collect::<Vec<_>>(),
    )
}
