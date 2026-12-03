//! The COUNT expression-subquery engine's two statement-shape UNION scans
//! (`eval_count_query`): the explicit-vs-omitted RETURN mix and the
//! omitted-RETURN-requires-UNION-ALL rule. Both compositions are rejected
//! before the executor ever sees them for parsed text — the parser's
//! COUNT-site check first, then the front's validate battery
//! (`relate-front`'s `validate_count_subquery_union_shapes`, the
//! statically decidable home of the rules); these per-row scans stay as
//! defense-in-depth for callers that bypass validation, raising the
//! identical messages. The `nested_body` admission battery below is the
//! same pattern for the read-only composition rule: the planner's
//! canonical gates refuse every parsed spelling, so hand-built IR is the
//! only caller left, and the seam must answer exactly as the planner
//! does.

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::{CallArgs, CallScope, Clause, Expr, Query, SingleQuery, YieldItems};
use relate_names::SmallName;

use super::subquery_eval::eval_count_query;
use crate::graph::{Graph, Procedure};
use crate::overlay::ExecGraph;
use crate::row::Row;

/// A COUNT body query with `parts`' clause lists as its UNION branches,
/// joined by `union_all` — the shape the classification scan reads. The
/// queries are built by hand for exactly the reason the scans exist: no
/// product path can produce them anymore (the scans fire before any part
/// runs, so the branch clause lists only need the tails the
/// classification reads).
fn run_count(parts: Vec<Vec<Clause>>, union_all: Vec<bool>) -> Result<Value> {
    let query = Query {
        parts: parts
            .into_iter()
            .map(|clauses| SingleQuery { clauses })
            .collect(),
        union_all,
        next: None,
    };
    let g = Graph::default();
    let view = ExecGraph::read(&g);
    eval_count_query(&view, &Row::new(), &BTreeMap::new(), &query)
}

/// The classification scan still rejects a query whose parts mix an
/// explicit RETURN tail with omitted ones, handed to it directly —
/// defense-in-depth for a caller that bypasses front validation. The
/// message is byte-identical to the one the front battery raises (which
/// the lowering boundary wraps in the same `syntax error:` prefix).
#[test]
fn the_mix_scan_rejects_a_mixed_query_defense_in_depth() {
    let err: Error = run_count(
        vec![
            vec![Clause::Return {
                distinct: false,
                group_by: None,
                items: Vec::new(),
                order: Vec::new(),
                skip: None,
                limit: None,
            }],
            Vec::new(),
        ],
        vec![true],
    )
    .expect_err("the mix scan rejects the query");
    assert_eq!(
        err.to_string(),
        "syntax error: DifferentColumnsInUnion: cannot mix explicit and omitted RETURN"
    );
}

/// The same for the second rule: an all-omitted body whose branches join
/// with a plain UNION (not UNION ALL).
#[test]
fn the_omitted_scan_rejects_a_distinct_join_defense_in_depth() {
    let err: Error = run_count(vec![Vec::new(), Vec::new()], vec![false])
        .expect_err("the omitted scan rejects the query");
    assert_eq!(
        err.to_string(),
        "syntax error: DifferentColumnsInUnion: omitted RETURN requires UNION ALL"
    );
}

/// One hand-built single-part EXISTS body over `clauses` on `graph` —
/// the admission battery's runner. Hand-built for the same reason the
/// classification scans above are: the planner's gates refuse every
/// parsed spelling of these bodies, so no product path can produce them
/// and the executor's seam is the only gate left to pin.
fn run_exists(graph: &Graph, clauses: Vec<Clause>) -> Result<Value> {
    let view = ExecGraph::read(graph);
    super::subquery_eval::eval_exists_query(
        &view,
        &Row::new(),
        &BTreeMap::new(),
        &single_part(clauses),
    )
}

/// One single-part query over `clauses` — the nested-body builder the
/// admission battery's `CALL { … }` shape needs.
fn single_part(clauses: Vec<Clause>) -> Query {
    Query {
        parts: vec![SingleQuery { clauses }],
        union_all: Vec::new(),
        next: None,
    }
}

/// The `nested_body` admission asks the planner's canonical question —
/// the `FINISH` gate, and `query_contains_write`'s conservative table
/// with nested-body descent and the `call_is_write` registry predicate —
/// so the four shapes the seam's old per-clause spelling let past are
/// refused here exactly as validation refuses their parsed spellings: a
/// write nested inside a `CALL { … }` body, a top-level `FINISH`, a
/// `LOAD CSV`, and a store-registered procedure call (registration alone
/// counts). The void-call body — this seam's own unit-row family —
/// still runs.
#[test]
fn the_admission_refuses_what_the_planner_refuses() {
    let g = Graph::default();
    // A write nested inside a CALL { … } body: the Read-class subquery
    // clause itself passes a per-clause gate; the admission's walk
    // descends into the body and finds the CREATE.
    let nested_write = vec![Clause::CallSubquery {
        query: Box::new(single_part(vec![Clause::Create {
            patterns: Vec::new(),
        }])),
        optional: false,
        scope: CallScope::None,
        in_transactions: None,
    }];
    let err: Error =
        run_exists(&g, nested_write).expect_err("a write nested in a CALL body is refused");
    assert_eq!(
        err.to_string(),
        "syntax error: InvalidClauseComposition: writes are not allowed in subquery expressions"
    );
    // A FINISH body: the planner's own gate, at the seam.
    let err: Error = run_exists(&g, vec![Clause::Finish]).expect_err("a FINISH body is refused");
    assert_eq!(
        err.to_string(),
        "syntax error: InvalidClauseComposition: FINISH is not allowed in a subquery expression"
    );
    // A LOAD CSV body: the conservative table the planner reads counts
    // it (ADR-0332), where the composition table the old seam read did
    // not.
    let load_csv = vec![Clause::LoadCsv {
        with_headers: false,
        url: Expr::String("file:///probe.csv".to_string()),
        variable: SmallName::from("row"),
        field_terminator: None,
    }];
    let err: Error = run_exists(&g, load_csv).expect_err("a LOAD CSV body is refused");
    assert_eq!(
        err.to_string(),
        "syntax error: InvalidClauseComposition: writes are not allowed in subquery expressions"
    );
    // A store-registered procedure call: the registry predicate counts
    // registration alone (the namespace gates' question), where the
    // effect predicate the old seam read saw only built-in flags.
    let g = Graph::default();
    g.register_procedure(Procedure {
        name: "probe.rows".to_string(),
        ..Procedure::default()
    });
    let registered_call = vec![Clause::Call {
        name: SmallName::from("probe.rows"),
        args: CallArgs::Implicit,
        yield_items: YieldItems::Default,
        optional: false,
        where_clause: None,
    }];
    let err: Error =
        run_exists(&g, registered_call).expect_err("a store-registered procedure call is refused");
    assert_eq!(
        err.to_string(),
        "syntax error: InvalidClauseComposition: writes are not allowed in subquery expressions"
    );
    // The control: a void call — no YIELD, no write — still runs, and
    // the body keeps its one unit row.
    let void_call = vec![Clause::Call {
        name: SmallName::from("db.awaitIndexes"),
        args: CallArgs::Implicit,
        yield_items: YieldItems::Default,
        optional: false,
        where_clause: None,
    }];
    assert_eq!(
        run_exists(&Graph::default(), void_call),
        Ok(Value::Bool(true))
    );
}
