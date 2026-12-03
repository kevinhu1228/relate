//! The READ access mode (ADR-0742): `Connection::set_access_mode` arms
//! the plan gate, which refuses — before any work is done, with the
//! AccessMode error — every statement that would change the graph or the
//! catalog (the write-attempt fact, `plan_mutates_store`, stated once in
//! the engine's `access_mode_gate_error`; a read-only `CALL { … }`
//! admits), while reads and the writable default are untouched.

use crate::common;

use common::{connection, err_text};
use relate::{AccessMode, Connection};

/// The refused-run read's text-asserting core: runs `statement` under
/// READ mode, asserts the AccessMode refusal and returns its text — the
/// one spelling of every refusal assert in this file, so no refusal
/// passes on an unrelated error.
fn refused_in_read_mode(conn: &mut Connection, statement: &str) -> String {
    conn.set_access_mode(AccessMode::Read);
    let err = err_text(conn.query(statement));
    assert!(
        err.contains("Writing in read access mode not allowed. Attempted write to neo4j"),
        "{statement}: {err}"
    );
    err
}

/// [`refused_in_read_mode`] plus the writable restore — the standalone
/// refusal-list reads, which step the mode explicitly.
fn refused_text(conn: &mut Connection, statement: &str) -> String {
    let err = refused_in_read_mode(conn, statement);
    conn.set_access_mode(AccessMode::Write);
    err
}

/// Every statement class that changes the graph or the catalog is
/// refused with the AccessMode text naming the routed database — data
/// writes, read-writes, schema commands, writing subquery bodies and
/// writes-flagged built-in calls — while a read runs unchanged.
#[test]
fn a_read_mode_refuses_every_writing_statement_class() {
    let mut conn = connection();
    for statement in [
        // a write: no returned columns
        "CREATE (:Probe {k: 1})",
        // a read-write: a write with returned columns
        "CREATE (p:Probe {k: 1}) RETURN p.k AS n",
        // a schema command
        "CREATE CONSTRAINT probe_k FOR (n:Probe) REQUIRE n.k IS UNIQUE",
        // a data update
        "MATCH (n:NoMatch) SET n.k = 1",
        // a writing `CALL { … }` body — the walk descends into it
        "CALL { CREATE (:Probe {k: 1}) } RETURN 1 AS n",
        "CALL { MATCH (n:NoMatch) SET n.k = 1 } RETURN 1 AS n",
        // a compat writer (ADR-0699): the front end rewrites it into the
        // `SET` it stands for and eliminates the CALL, so the refusal is
        // the write clause it became
        "MATCH (n:NoMatch) CALL apoc.create.addLabels([n], ['X']) YIELD node RETURN node",
        // a direct writes-flagged built-in call — the effect question:
        // this arm alone guards the calls the rewrite never produces
        // (the ontology family writes this way)
        "CALL db.createLabel('Probe')",
        // EXPLAIN-wrapped: the gate is plan-based, like its siblings
        "EXPLAIN CREATE (:Probe {k: 1})",
    ] {
        refused_text(&mut conn, statement);
    }
    // A read runs under the mode, including the shapes the conservative
    // query-type classifier counts as writes: a read-only `CALL { … }`
    // body and the wrapped statement's classification stay metadata.
    let explained = "EXPLAIN CREATE (p:Probe {k: 1}) RETURN p.k AS n";
    refused_in_read_mode(&mut conn, explained);
    conn.set_access_mode(AccessMode::Read);
    for statement in [
        "RETURN 1 AS n",
        "CALL { RETURN 1 AS x } RETURN x",
        "CALL { MATCH (n:NoMatch) RETURN n } RETURN n",
        "CALL db.labels()",
    ] {
        conn.query(statement)
            .unwrap_or_else(|e| panic!("{statement}: a read must run under READ mode: {e}"));
    }
    conn.set_access_mode(AccessMode::Write);
}

/// A store-registered procedure is a static row table, not a write: its
/// call runs under READ mode (the effect question, not the namespace
/// gate's could-write question).
#[test]
fn a_registered_procedure_call_runs_in_read_mode() {
    let db = common::database();
    db.register_procedure(relate::Procedure {
        name: "custom.ping".to_string(),
        arg_names: vec![],
        arg_types: vec![],
        yield_names: vec!["ok".to_string()],
        rows: vec![std::collections::BTreeMap::from([(
            "ok".to_string(),
            relate::Value::Bool(true),
        )])],
    })
    .unwrap();
    let mut conn = db.connect().unwrap();
    conn.set_access_mode(AccessMode::Read);
    let result = conn.query("CALL custom.ping() YIELD ok RETURN ok").unwrap();
    assert_eq!(result.rows.len(), 1);
}

/// The refusal is classified through the engine's one error table: the
/// Neo4j code drivers branch on, Neo4j's access-rule GQLSTATUS, never
/// retryable.
#[test]
fn the_access_mode_refusal_is_classified_with_neo4js_codes() {
    let mut conn = connection();
    conn.set_access_mode(AccessMode::Read);
    let err = conn.query("CREATE (:Probe {k: 1})").unwrap_err();
    let info = relate_error::error_info(&err);
    assert_eq!(info.neo4j_code, relate_error::ACCESS_MODE_CODE);
    assert_eq!(info.neo4j_code, "Neo.ClientError.Statement.AccessMode");
    assert_eq!(info.gql_status, "42N02");
    assert!(!info.retryable);
    conn.set_access_mode(AccessMode::Write);
}

/// A refused statement writes nothing: the count probe after the refusal
/// reads zero (under the same READ mode — the probe is itself a read).
#[test]
fn a_refused_write_writes_nothing() {
    let mut conn = connection();
    refused_in_read_mode(&mut conn, "CREATE (:Probe {k: 1})");
    let result = conn.query("MATCH (p:Probe) RETURN count(p) AS n").unwrap();
    assert_eq!(result.rows[0][0], relate::Value::Int(0));
}

/// The mode covers every statement of an open transaction — a read among
/// them runs — and the refusal, like any failed statement, poisons the
/// transaction for a rollback; the writable default stands after the
/// transaction ended.
#[test]
fn a_read_mode_covers_every_statement_of_a_transaction() {
    let mut conn = connection();
    conn.begin().unwrap();
    conn.set_access_mode(AccessMode::Read);
    // A read runs under the mode inside the transaction.
    let result = conn.query("RETURN 1 AS n").unwrap();
    assert_eq!(result.rows.len(), 1);
    // The refusal — asserted as the AccessMode message — like any failed
    // statement ends the transaction's usable life; the rollback
    // releases it.
    refused_in_read_mode(&mut conn, "CREATE (:Probe {k: 1})");
    assert!(conn.query("RETURN 1 AS n").is_err());
    conn.rollback().unwrap();
    // The mode is the caller's per-request fact, not the transaction's:
    // re-resolving it the way a surface does (a fresh request with no
    // mode) arms the writable default again.
    conn.set_access_mode(AccessMode::Write);
    conn.query("CREATE (:Probe {k: 2})").unwrap();
    let result = conn.query("MATCH (p:Probe) RETURN count(p) AS n").unwrap();
    assert_eq!(result.rows[0][0], relate::Value::Int(1));
}

/// The mode is per request, the way a statement budget is: re-arming the
/// writable default between statements is the surface's own resolution,
/// and it holds across auto-commit and explicit transactions alike.
#[test]
fn the_mode_is_re_resolved_per_request() {
    let mut conn = connection();
    // Read, then writable again, in two consecutive auto-commit requests.
    refused_in_read_mode(&mut conn, "CREATE (:A {k: 1})");
    conn.set_access_mode(AccessMode::Write);
    conn.query("CREATE (:A {k: 1})").unwrap();
    // And back to read — the count probe runs under it, a read.
    refused_in_read_mode(&mut conn, "CREATE (:A {k: 2})");
    let result = conn.query("MATCH (a:A) RETURN count(a) AS n").unwrap();
    assert_eq!(result.rows[0][0], relate::Value::Int(1));
}
