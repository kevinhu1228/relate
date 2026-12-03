//! The recursive aggregate-expression evaluator: aggregate calls read their
//! group's resolved accumulators, every non-aggregate leaf reads the seed row, and the transparent
//! combinators (map, list, comprehension, CASE, binary, …) recurse through
//! the same scope.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

use relate_core::{Error, Result, Value};
use relate_ir::{walk_scope_children, ChildScope, Expr};
use relate_names::SmallName;

use crate::eval::{binary, eval, eval_case_with, expr_vars, row_independent_leaf, short_circuit};
use crate::overlay::ExecGraph;
use crate::row::Row;

/// One group's resolved aggregate calls, read back by the evaluator.
pub(crate) struct FoldedGroup<'e> {
    values: Vec<(&'e Expr, Result<Value>)>,
}

impl<'e> FoldedGroup<'e> {
    pub(super) fn new(values: Vec<(&'e Expr, Result<Value>)>) -> Self {
        Self { values }
    }

    /// The value of the call at `expr` (by identity).
    fn value(&self, expr: &Expr) -> Result<Value> {
        self.values
            .iter()
            .find(|(site, _)| std::ptr::eq(*site, expr))
            .map(|(_, value)| value.clone())
            .unwrap_or_else(|| {
                Err(Error::internal(
                    "an aggregate call was not discovered before the group resolved",
                ))
            })
    }
}

/// The scope one aggregation evaluation reads, travelling through the
/// recursion: where an aggregate call's value comes from. A folded group
/// supplies the resolved accumulators plus the `seed` row a non-aggregate
/// leaf is asked about; the discovery pass that finds the call sites the
/// accumulators are built for supplies nowhere (the call is recorded and
/// reads as null, and there is no seed row).
#[derive(Clone, Copy)]
pub(crate) enum AggScope<'a, 'e> {
    Folded {
        folded: &'a FoldedGroup<'e>,
        seed: Option<&'a Row>,
    },
    Discover(&'a RefCell<Vec<&'e Expr>>),
}

impl<'a, 'e> AggScope<'a, 'e> {
    /// A projection item's scope: aggregate calls read the group's resolved
    /// values, non-aggregate leaves ask about `seed` — the group's first
    /// row, or (ADR-0453) an importing subquery's scope row for the phantom
    /// keyless group, whose imports are per-row constants present even
    /// when the body's rows are gone; `None` for an empty group elsewhere.
    /// An `ORDER BY` key's or HAVING's scope is the same with the projected
    /// output row as `seed`: aggregate calls still read the group, every
    /// non-aggregate leaf asks about the row whose names the projection's
    /// aliases shadow.
    pub(crate) fn of_group(folded: &'a FoldedGroup<'e>, seed: Option<&'a Row>) -> Self {
        Self::Folded { folded, seed }
    }

    /// The discovery pass: aggregate calls are recorded into `found`.
    pub(super) fn discovering(found: &'a RefCell<Vec<&'e Expr>>) -> Self {
        Self::Discover(found)
    }

    /// The row a non-aggregate leaf is asked about; the discovery pass has
    /// none.
    fn seed(&self) -> Option<&'a Row> {
        match self {
            Self::Folded { seed, .. } => *seed,
            Self::Discover(_) => None,
        }
    }

    /// The value of the aggregate call at `call`, or its recording.
    fn aggregate_call(&self, call: &'e Expr) -> Result<Value> {
        match self {
            Self::Folded { folded, .. } => folded.value(call),
            Self::Discover(found) => {
                found.borrow_mut().push(call);
                Ok(Value::Null)
            }
        }
    }

    /// Whether this is the discovery pass, whose combinators stop after
    /// their children are walked.
    fn is_discovery(&self) -> bool {
        matches!(self, Self::Discover(_))
    }
}

/// The base of this evaluation's synthetic child names.
const SYNTHETIC_CHILD_PREFIX: &str = "__agg_c";

/// The prefix of this evaluation's synthetic child names:
/// [`SYNTHETIC_CHILD_PREFIX`], lengthened until no seed column and no
/// variable `expr` reads starts with it, so a synthetic binding can never
/// shadow a user variable (a user may spell a name in the internal `__`
/// namespace).
fn fresh_prefix(graph: &ExecGraph<'_>, seed: Option<&Row>, expr: &Expr) -> String {
    let mut read = HashSet::new();
    expr_vars(expr, &mut read);
    let seed_columns = seed
        .into_iter()
        .flat_map(|row| row.keys().map(String::as_str));
    graph.uncolliding_prefix(
        SYNTHETIC_CHILD_PREFIX,
        read.iter().map(String::as_str).chain(seed_columns),
    )
}

/// Bind `child` under its synthetic `name` and return the `Expr::Variable`
/// that reads it back — one pass over both sides, so the name stream the
/// combinator inserts and the names its rebuilt expression references
/// cannot drift apart.
fn bind_child<'e>(children: &mut Vec<(String, &'e Expr)>, name: String, child: &'e Expr) -> Expr {
    children.push((name.clone(), child));
    // The synthetic combinator name enters the IR's name domain here,
    // classified once at construction.
    Expr::Variable(SmallName::from_name(&name))
}

/// Bind every enclosing-scope child of `expr` under a synthetic
/// `{prefix}{i}` name (collected into `children`) and rebuild `expr` so
/// those positions read the synthetic variables — the one bind-and-rebuild
/// every compound agg arm rides. The IR's scope model
/// ([`walk_scope_children`]) is the whole classification: a
/// comprehension's source (and a `reduce`'s initial and list) is
/// enclosing — it folds the group here, bound under its synthetic name —
/// while the per-element bodies (a comprehension's predicate and
/// projection, a quantifier's predicate, a `reduce`'s expression and
/// predicate) stay the original subtrees, evaluated inside the rebuilt
/// form's own scope; every other variant's children are all enclosing.
/// The canonical rebuild ([`Expr::map_children`]) walks the same children
/// in the same order, so the name stream and the rebuild positions cannot
/// drift — the cursor's exhaustion is the invariant that pins it.
///
/// Each enclosing child is recursively `agg_eval`'d under its synthetic
/// name and the rebuilt expression runs as scalar `eval` over a row seeded
/// from the scope's seed row (a harmless superset of whatever the child
/// leaves read). The single-wrapper positions (unary, property, IS TYPE,
/// IS NORMALIZED, the chrono comparisons, subscripts, slices, map
/// projections, non-aggregate calls) bind every child; the front leaves
/// them open, this is the executor's classification. List and map
/// literals ride the same walk, so scalar `eval`'s per-allocation charge
/// holds on this second evaluation path. CASE keeps its own folded-pass
/// arm — its arms must select before they evaluate — while its discovery
/// rides this shared walk (ADR-0198 ruling 2).
fn bind_enclosing_children<'e>(
    expr: &'e Expr,
    prefix: &str,
    children: &mut Vec<(String, &'e Expr)>,
) -> Expr {
    let mut replacements: Vec<Expr> = Vec::new();
    walk_scope_children(expr, &mut |child, scope| match scope {
        ChildScope::Enclosing => replacements.push(bind_child(
            children,
            format!("{prefix}{}", replacements.len()),
            child,
        )),
        ChildScope::Element(_) => replacements.push(child.clone()),
    });
    let mut replacements = replacements.into_iter();
    expr.map_children::<std::convert::Infallible>(&mut |_| {
        Ok(replacements
            .next()
            .expect("map_children rebuilds exactly the children walk_scope_children visited"))
    })
    .expect("the rebuild is infallible when every child position is filled")
}

/// Evaluate `expr` in `scope`. An aggregate call reads the value its
/// group's accumulator resolved to (the group's rows were streamed through
/// the accumulators, never retained); every non-aggregate leaf evaluates
/// against the seed row. No seed means an empty group: there is no row to
/// ask, so a non-aggregate leaf is null.
pub(crate) fn agg_eval<'e>(
    graph: &ExecGraph<'_>,
    scope: AggScope<'_, 'e>,
    expr: &'e Expr,
    params: &BTreeMap<String, Value>,
) -> Result<Value> {
    match expr {
        Expr::CountStar => scope.aggregate_call(expr),
        Expr::Function { name, .. } => {
            // The canonical aggregate classification lives in
            // `relate-ir` (single definition, re-exported by
            // `relate-front::agg`; lowering has already canonicalized
            // alias spellings). One classify answers both questions —
            // whether this is an aggregate at all, and which kind — so the
            // aggregate-call policy below reads the same table, not a second
            // spelling of it. A non-aggregate function keeps the transparent
            // scalar wrapper: every argument is an enclosing child of the
            // compound bind-and-rebuild.
            if name.with_str(relate_ir::classify_aggregate).is_none() {
                return agg_eval_compound(graph, scope, expr, params);
            }
            scope.aggregate_call(expr)
        }
        // ADR-0198 ruling 2: an aggregate call in any CASE arm belongs to
        // this enclosing projection, so the discovery pass walks every
        // WHEN condition, THEN result and ELSE — which arm a group takes
        // is not knowable before it folds. Discovery therefore rides the
        // one bind-and-rebuild ([`agg_eval_compound`], the canonical walk
        // every compound takes) rather than a second listing of CASE's
        // child layout; the folded pass then reads the one shared CASE
        // policy ([`eval_case_with`]) with this evaluator, so a CASE over
        // an aggregate selects as lazily as the row-scalar form: an
        // unselected arm's scalar expression — an erroring division, say
        // — never evaluates, while the aggregate call it carries was
        // still folded with the group.
        Expr::Case {
            when_then,
            else_expr,
        } => {
            if scope.is_discovery() {
                return agg_eval_compound(graph, scope, expr, params);
            }
            eval_case_with(when_then, else_expr, |expr| {
                agg_eval(graph, scope, expr, params)
            })
        }
        // The same absorbing-constant fold `eval`'s scalar `Expr::Binary`
        // arm applies (`count(*) OR true` never evaluates `count(*)`): tried
        // before the bind-and-rebuild, which would otherwise `agg_eval` the
        // discarded operand — discovering and computing an aggregate call
        // the folded value never reads. A non-absorbing binary node falls
        // through to the same compound path every other arm below rides.
        Expr::Binary { op, left, right } => match op.absorbing_constant(left, right) {
            Some(_) if scope.is_discovery() => Ok(Value::Null),
            Some(folded) => Ok(Value::Bool(folded)),
            // Outside discovery a decided left operand ends the connective
            // as it does in `eval` (ADR-0761): the right operand's scalar
            // parts (`1 / x`) are never evaluated. Both operands are read
            // once — the left's aggregates are already bound — and combined
            // directly, so a nested chain stays linear.
            None if op.decisive_value().is_some() && !scope.is_discovery() => {
                let l = agg_eval(graph, scope, left, params)?;
                match short_circuit(*op, &l)? {
                    Some(decided) => Ok(Value::Bool(decided)),
                    None => binary(graph, *op, l, agg_eval(graph, scope, right, params)?),
                }
            }
            None => agg_eval_compound(graph, scope, expr, params),
        },
        // Every compound arm rides the one bind-and-rebuild (see
        // `bind_enclosing_children`, which owns the rationale).
        Expr::List(_)
        | Expr::Map(_)
        | Expr::ListComp { .. }
        | Expr::MapComp { .. }
        | Expr::Quantifier { .. }
        | Expr::Reduce { .. }
        | Expr::AllReduce { .. }
        | Expr::Unary { .. }
        | Expr::Property { .. }
        | Expr::IsType { .. }
        | Expr::IsNormalized { .. }
        | Expr::ChronoCompare { .. }
        | Expr::Subscript { .. }
        | Expr::Slice { .. }
        | Expr::MapProjection { .. } => agg_eval_compound(graph, scope, expr, params),
        // The row-independent leaves resolve without a seed, so an empty
        // group keeps the literal's result (ADR-0503); every other leaf
        // asks the seed row, and there is none for an empty group.
        _ => match row_independent_leaf(expr, params) {
            Some(leaf) => leaf,
            None => match scope.seed() {
                Some(row) => eval(graph, row, expr, params),
                None => Ok(Value::Null),
            },
        },
    }
}

/// The one compound bind-and-rebuild tail: bind every enclosing child of
/// `expr` under its synthetic name, then delegate the rebuild — which
/// references those names via `Expr::Variable` — to scalar `eval` over
/// the seeded row (see [`agg_eval_combinator`]).
fn agg_eval_compound<'e>(
    graph: &ExecGraph<'_>,
    scope: AggScope<'_, 'e>,
    expr: &'e Expr,
    params: &BTreeMap<String, Value>,
) -> Result<Value> {
    let mut children = Vec::new();
    let prefix = fresh_prefix(graph, scope.seed(), expr);
    let rebuilt = bind_enclosing_children(expr, &prefix, &mut children);
    agg_eval_combinator(graph, scope, &children, params, rebuilt)
}

/// Shared shape of the transparent-combinator arms: recursively `agg_eval`
/// each child, bind the results under their synthetic `__agg_*` names in a
/// row seeded from the scope's seed row (cloned, or default when there is
/// none), and delegate the `rebuilt` combinator — which references those
/// names via `Expr::Variable` — to scalar `eval`.
fn agg_eval_combinator<'e>(
    graph: &ExecGraph<'_>,
    scope: AggScope<'_, 'e>,
    children: &[(String, &'e Expr)],
    params: &BTreeMap<String, Value>,
    rebuilt: Expr,
) -> Result<Value> {
    let mut row = scope.seed().cloned().unwrap_or_default();
    for (name, child) in children {
        row.insert(name.as_str().into(), agg_eval(graph, scope, child, params)?);
    }
    if scope.is_discovery() {
        // The children are walked and recorded; the wrapper runs over the
        // folded values only once a group has them.
        return Ok(Value::Null);
    }
    eval(graph, &row, &rebuilt, params)
}

#[cfg(test)]
mod tests {
    use relate_core::Value;

    use crate::exec::test_support::exec_cypher;
    use crate::graph::Graph;

    /// A grouping key spelled in the internal `__agg_c` namespace is the
    /// user's variable: the synthetic child bindings must not shadow it
    /// inside a per-element body.
    #[test]
    fn a_user_variable_in_the_synthetic_namespace_is_not_shadowed() {
        let g = Graph::default();
        let base = super::SYNTHETIC_CHILD_PREFIX;
        for name in [
            format!("{base}0"),
            base.to_string(),
            format!("{base}_0"),
            format!("{base}___0"),
        ] {
            let result = exec_cypher(
                &g,
                &format!(
                    "WITH 7 AS {name} RETURN {name}, \
                     [x IN [1] | x + {name}] + [count(*)] AS r"
                ),
            );
            assert_eq!(
                result.rows[0][1],
                Value::List(vec![Value::Int(8), Value::Int(1)].into()),
                "variable {name}"
            );
        }
    }
}
