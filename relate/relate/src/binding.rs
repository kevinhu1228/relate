//! Wire adapters and error metadata shared by the language bindings (the C ABI
//! clients, Python, and the browser surface). [`binding_error_metadata`] is the single
//! source of truth for the *bindings'* error class names — including OpenCypher
//! error names nested inside an outer message, resolved through the one
//! canonical scan — so bindings must not re-scan error strings themselves.
//! The classification *facts* (the Neo4j code, the GQLSTATUS, the stage, the
//! retryable bit) are not here at all: they are single-sourced in
//! `relate_error::error_info` (ADR-0502 §2), which this crate re-exports
//! as [`error_info`](crate::error_info).

use std::collections::BTreeMap;

use indexmap::IndexMap;

use relate_error::{nested_error_class, NestedErrorClass};
use relate_model::serde_value::try_json_to_param_value;
use relate_model::wire;
use relate_storage::{cypher_to_value, plan_value_to_cypher, value_to_cypher};

use crate::{ArithmeticFailure, Connection, Error, QueryResult, QueryStats, Value};

/// Convert positional planner rows to the named Relate value rows used by
/// language bindings and Arrow conversion.
pub fn query_result_to_cypher_rows(
    result: &QueryResult,
) -> Vec<IndexMap<String, relate_model::CypherValue>> {
    result
        .rows
        .iter()
        .map(|row| {
            result
                .header
                .columns
                .iter()
                .enumerate()
                .map(|(i, column)| {
                    // Engine rows are rectangular by contract (the same
                    // invariant `stamp_column_types` enforces); a short row
                    // is a contract break, not a null.
                    let value = row
                        .get(i)
                        .cloned()
                        .expect("engine rows are rectangular: one value per column");
                    (column.clone(), value_to_cypher(&value))
                })
                .collect()
        })
        .collect()
}

/// Stable Relate wire stats: the one rendering of a statement's counters
/// for every surface (HTTP, FFI, Python, MCP, WASM and Bolt, ADR-0309), with
/// Neo4j's update-counter semantics: labels count per node,
/// `properties_set` counts every property write (a `REMOVE n.p` included),
/// and the schema counters are the engine's index and constraint DDL counts.
pub fn query_stats_to_wire(stats: &QueryStats) -> relate_model::wire::WireStatsSnapshot {
    // Every counter is invariantly non-negative — the executor only
    // accumulates counts (an `IF NOT EXISTS` no-op yields 0, never a
    // negative). The i64 → u64 boundary states that invariant instead of
    // clamping it, so a counter that ever went negative fails loudly here
    // rather than reporting a silent 0.
    let count = |n: i64| u64::try_from(n).expect("update counters are non-negative");
    relate_model::wire::WireStatsSnapshot {
        nodes_created: count(stats.nodes_created),
        nodes_deleted: count(stats.nodes_deleted),
        relationships_created: count(stats.relationships_created),
        relationships_deleted: count(stats.relationships_deleted),
        properties_set: count(stats.properties_written),
        labels_added: count(stats.node_labels_added),
        labels_removed: count(stats.node_labels_removed),
        indexes_added: count(stats.indexes_added),
        indexes_removed: count(stats.indexes_removed),
        constraints_added: count(stats.constraints_added),
        constraints_removed: count(stats.constraints_removed),
    }
}

/// Decode a JSON object of query parameters, as the bindings receive them.
///
/// Every nested JSON object, including one containing `__type`, is an
/// ordinary parameter map (`try_json_to_param_value`); typed values are
/// constructed in Cypher, e.g. `point($coords)` or `date($iso)`. Invalid
/// JSON, a non-object, and unrepresentable numbers are errors that name the
/// parameter.
///
/// ```
/// use relate::{params_from_json, Value};
///
/// let params = params_from_json(r#"{"n": 1.0, "p": {"__type": "point"}}"#).unwrap();
/// assert_eq!(params["n"], Value::Float(1.0));
/// assert!(matches!(params["p"], Value::Map(_)));
/// assert!(params_from_json("[1]").unwrap_err().contains("JSON object"));
/// ```
pub fn params_from_json(text: &str) -> Result<BTreeMap<String, Value>, String> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value) => params_from_value(&value),
        Err(e) => Err(format!("invalid params JSON: {e}")),
    }
}

/// Decode query parameters from an already-parsed JSON value, as surfaces
/// that hold a parsed request body (the HTTP Query API, the MCP server)
/// receive them. The typed sibling of [`params_from_json`], sharing its
/// conversion: the value must be an object; every nested object, including
/// one containing `__type`, is an ordinary parameter map
/// (`try_json_to_param_value`); typed values are constructed in Cypher,
/// e.g. `point($coords)` or `date($iso)`. A non-object and unrepresentable
/// numbers are errors that name the parameter.
///
/// ```
/// use relate::{params_from_value, Value};
///
/// let params = params_from_value(&serde_json::json!({"n": 1.0, "p": {"__type": "point"}})).unwrap();
/// assert_eq!(params["n"], Value::Float(1.0));
/// assert!(matches!(params["p"], Value::Map(_)));
/// assert!(params_from_value(&serde_json::json!([1])).unwrap_err().contains("JSON object"));
/// ```
pub fn params_from_value(value: &serde_json::Value) -> Result<BTreeMap<String, Value>, String> {
    match value {
        serde_json::Value::Object(map) => params_from_map(map),
        _ => Err("params must be a JSON object".to_string()),
    }
}

/// The map-taking fold `params_from_value` wraps: callers that already
/// hold the parameters as a JSON map skip the `Value` re-wrap (and its
/// clone) — the HTTP plain fold and the MCP tools (ADR-0425).
///
/// ```
/// use relate::{params_from_map, Value};
///
/// let map = serde_json::json!({"n": 1.0, "p": {"__type": "point"}});
/// let params = params_from_map(map.as_object().unwrap()).unwrap();
/// assert_eq!(params["n"], Value::Float(1.0));
/// assert!(matches!(params["p"], Value::Map(_)));
/// ```
pub fn params_from_map(
    map: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, Value>, String> {
    params_from_map_with(map, plain_param_value)
}

/// The plain fold's one value decoder: a JSON value to the engine value the
/// plain (and typed) parameter dialects bind — every nested object, even one
/// with a `__type` key, is an ordinary map, and typed values are built in
/// Cypher. [`params_from_map`] and a dialect that decodes its own non-JSON
/// shapes (the HTTP typed fold uses it for every leaf it does not special-
/// case) share it, so the two cannot bind different values.
///
/// ```
/// use relate::{plain_param_value, Value};
///
/// let map = serde_json::json!({"__type": "point", "x": 1});
/// assert!(matches!(plain_param_value(&map).unwrap(), Value::Map(_)));
/// ```
pub fn plain_param_value(value: &serde_json::Value) -> Result<Value, String> {
    try_json_to_param_value(value)
        .map(|cypher| cypher_to_value(&cypher))
        .map_err(|e| e.to_string())
}

/// The per-entry walk both parameter folds share: `decode` turns one JSON
/// value into an engine value, then the entry gets the `parameter <name>:
/// <error>` prefix and ADR-0462's depth check (every JSON parameter entry —
/// HTTP plain/typed, MCP, FFI, Rust API — passes one of the two folds, so
/// this covers them all; Bolt and Python reject deeper nesting at their own
/// 128 limits first). [`params_from_map`] passes the plain fold's decoder; a
/// dialect whose values cannot ride JSON — the HTTP typed fold, whose
/// non-finite `Float` has no JSON number — passes its own.
///
/// ```
/// use relate::{params_from_map_with, params_from_map, Value};
///
/// let map = serde_json::json!({"n": 1.0});
/// let params = params_from_map(map.as_object().unwrap()).unwrap();
/// assert_eq!(params["n"], Value::Float(1.0));
/// // A custom decoder is an ordinary closure over one JSON value.
/// let doubled = params_from_map_with(map.as_object().unwrap(), |v| {
///     v.as_f64().map(|f| Value::Float(f * 2.0)).ok_or_else(|| "not a float".to_string())
/// })
/// .unwrap();
/// assert_eq!(doubled["n"], Value::Float(2.0));
/// ```
pub fn params_from_map_with(
    map: &serde_json::Map<String, serde_json::Value>,
    decode: impl Fn(&serde_json::Value) -> Result<Value, String>,
) -> Result<BTreeMap<String, Value>, String> {
    map.iter()
        .map(|(k, v)| {
            let value = decode(v).map_err(|e| format!("parameter {k}: {e}"))?;
            value
                .check_depth()
                .map_err(|e| format!("parameter {k}: {e}"))?;
            Ok((k.clone(), value))
        })
        .collect()
}

/// Run one statement and return its wire envelope: its result, or an error
/// envelope for an engine error or parameters that do not decode.
/// `params_json` is decoded by [`params_from_json`]; `None` or blank means
/// none. The WASM `execute` is this function.
///
/// ```
/// use relate::{execute_wire, Database};
///
/// let db = Database::open(":memory:")?;
/// let mut conn = db.connect()?;
/// let envelope = execute_wire(&mut conn, "RETURN $n AS n", Some(r#"{"n": 1.0}"#));
/// assert_eq!(envelope["rows"][0]["n"], 1.0);
/// assert!(execute_wire(&mut conn, "RETURN 1", Some("[1]"))["error"].is_string());
/// # Ok::<(), relate::Error>(())
/// ```
pub fn execute_wire(
    conn: &mut Connection,
    query: &str,
    params_json: Option<&str>,
) -> serde_json::Value {
    match optional_params(params_json) {
        Ok(params) => statement_envelope(conn.query_with_params(query, params)),
        Err(envelope) => envelope,
    }
}

/// Parameters from optional JSON text (`None` or blank means none), or the
/// error envelope for text that does not decode.
fn optional_params(
    params_json: Option<&str>,
) -> Result<BTreeMap<String, Value>, serde_json::Value> {
    match params_json.filter(|text| !text.trim().is_empty()) {
        None => Ok(BTreeMap::new()),
        Some(text) => params_from_json(text).map_err(|message| wire::error_envelope(&message)),
    }
}

/// A statement's wire envelope: its result, or an error envelope. A plan
/// past the plan-wire budget (ADR-0628) lands in the error-envelope arm —
/// its text states the scope: the statement itself executed; only its
/// plan document is refused.
fn statement_envelope(result: Result<QueryResult, Error>) -> serde_json::Value {
    match result.and_then(|result| query_result_to_wire(&result)) {
        Ok(envelope) => envelope,
        Err(e) => wire::error_envelope(&e.to_string()),
    }
}

/// Run a script of one or more statements and return one wire envelope per
/// statement run, in order.
///
/// Statements come from `relate_splitter::split_executable_statements`,
/// so comment-only pieces are skipped. Each runs with the same parameters
/// (`params_json`, decoded by [`params_from_json`]; `None` or blank means
/// none) and commits on its own. The run stops after the first envelope with
/// an error, so the statements before it stay applied. A blank or
/// comment-only script returns no envelopes; parameters that do not decode
/// return one error envelope and run nothing.
///
/// ```
/// use relate::{run_script_wire, Database};
///
/// let db = Database::open(":memory:")?;
/// let mut conn = db.connect()?;
/// let envelopes = run_script_wire(
///     &mut conn,
///     "CREATE (:City {name: $name}); // a note\nMATCH (c:City) RETURN c.name AS name",
///     Some(r#"{"name": "Oslo"}"#),
/// );
/// assert_eq!(envelopes.len(), 2);
/// assert_eq!(envelopes[1]["rows"][0]["name"], "Oslo");
/// # Ok::<(), relate::Error>(())
/// ```
pub fn run_script_wire(
    conn: &mut Connection,
    script: &str,
    params_json: Option<&str>,
) -> Vec<serde_json::Value> {
    let params = match optional_params(params_json) {
        Ok(params) => params,
        Err(envelope) => return vec![envelope],
    };
    let mut envelopes = Vec::new();
    for statement in relate_splitter::split_executable_statements(script) {
        let result = conn.query_with_params(&statement, params.clone());
        let failed = result.is_err();
        envelopes.push(statement_envelope(result));
        if failed {
            break;
        }
    }
    envelopes
}

/// Canonical JSON envelope shared by the C ABI language bindings.
///
/// The envelope carries the ADR-0224 `columnTypes` beside `columns`, fed
/// from the engine-stamped [`QueryResult::header`]`, and the ADR-0491
/// per-phase timing split (`parse_ms`/`plan_ms`/`execute_ms`) beside
/// `elapsed_ms`, fed from the header's phase timing through the
/// `QueryResult` phase accessors.
pub fn query_result_to_wire(result: &QueryResult) -> crate::Result<serde_json::Value> {
    let rows = query_result_to_cypher_rows(result);
    let wire_rows = relate_model::wire::rows_for_result(&result.header.columns, &rows);
    let stats = relate_model::wire::stats_to_wire_json(&query_stats_to_wire(&result.stats));
    // The structured plan document (LABS-418, ADR-0381) rides the envelope
    // as `plan` — null on a plain run — so a wire consumer (the WASM surface,
    // any C-ABI envelope reader) gets the plan beside the metadata. The
    // canonical builder owns the key. A plan past the plan-wire budget
    // (ADR-0628) fails the whole envelope with the typed refusal: the error
    // text states the scope — the statement itself executed; only its plan
    // document is refused.
    Ok(relate_model::wire::response_envelope(
        &result.header.columns,
        &result.header.column_types,
        wire_rows,
        stats,
        result.notifications(),
        timing_stamp_ms(result),
        plan_wire_json(result)?,
    ))
}

/// The statement's timing stamp for the canonical wire envelope (ADR-0491,
/// extended by LABS-1120): the ADR-0221 wall-clock total together with its
/// always-on PARSE / PLAN / EXECUTE split, the fine sub-split, and the
/// plan-cache outcome, each re-sourced through the one Duration→ms
/// conversion behind its `QueryResult` accessor — never a second conversion
/// site. The one projection every envelope-building surface calls (the wire
/// envelope here, the MCP tool result, the CLI and HTTP timing blocks): a
/// surface must not hand-spell the `TimingStampMs` literal, or the
/// re-sourcing policy drifts per surface.
pub fn timing_stamp_ms(result: &QueryResult) -> relate_model::wire::TimingStampMs {
    relate_model::wire::TimingStampMs {
        elapsed_ms: result.elapsed_ms(),
        parse_ms: result.parse_ms(),
        plan_ms: result.plan_ms(),
        execute_ms: result.execute_ms(),
        lex_parse_ms: result.lex_parse_ms(),
        rewrite_ms: result.rewrite_ms(),
        lower_ms: result.lower_ms(),
        result_generation_ms: result.result_generation_ms(),
        plan_cache: result.plan_cache().as_str(),
    }
}

/// The statement's structured plan document (`relate.plan/v1`,
/// LABS-418/ADR-0381) as a JSON value, or `None` when the statement carried
/// no plan. The one projection the surfaces hand out: the model's
/// [`relate_model::wire::plan_document`] over the engine's plan root,
/// with the result's remedy-bearing notifications joined per operator.
///
/// # Errors
///
/// A plan nesting past [`crate::MAX_PLAN_WIRE_DEPTH`] container levels —
/// ADR-0628's stack-safe budget — fails with the typed capacity refusal
/// whose text states the scope: the statement itself executed; only its
/// plan document is refused.
pub fn plan_wire_json(result: &QueryResult) -> crate::Result<Option<serde_json::Value>> {
    let Some(root) = result.plan_root() else {
        return Ok(None);
    };
    // The budget fires BEFORE the recursive producer build (the security
    // round's closure): the probe walks the typed tree iteratively, so a
    // past-budget plan refuses here — the typed error, its text stating
    // the scope — without `to_value` ever building the engine `Value`
    // tree on the caller's thread.
    root.ensure_plan_wire_budget()?;
    Ok(Some(relate_model::wire::plan_document(
        &plan_value_to_cypher(&root.to_value())?,
        root.statement_echo_opt(),
        result.notifications(),
    )))
}

/// The machine kind of an engine-internal failure (ADR-0745) — the one
/// spelling, published for the boundaries that fail without an engine
/// error to classify: the C ABI's boundary failures (a null or poisoned
/// handle, a refused argument, a caught panic) carry it in the error
/// shape's `kind` field, the same string the table below gives an
/// `Error::Internal`.
pub const INTERNAL_ERROR_KIND: &str = "InternalError";

/// Stable error metadata for Python's DB-API exception adapter.
///
/// The typed variants classify in the match below — the class travels as
/// data, never as rendered text to scan back. The one surviving message
/// scan resolves the still-stringly-typed constraint classes
/// (requires-properties, property-type, label-presence), which the executor
/// nests as `Name:` tokens inside outer messages, through the one canonical
/// scan (`relate_error::nested_error_class` — the same helper the
/// engine's classification reads, ADR-0502 §2); it scans the stringly
/// payload only, so a string that merely resembles a typed class's token no
/// longer adopts that class.
///
/// The `(kind, tck_class)` vocabulary is the bindings' presentation of an
/// error (the names Python maps onto the DB-API exception tree), kept here
/// as a consumer-side derivation per ADR-0502 §2: it is provably not a
/// function of the engine's `ErrorInfo` — a `Capacity` refusal and a
/// non-retryable `ResourceLimit` carry the same Neo4j code, GQLSTATUS,
/// stage and retryable verdict, yet the bindings name them differently
/// (`MemoryLimitExceeded` vs `ResourceLimitExceeded`). The classification
/// facts themselves are `relate_error::error_info`'s alone. The C ABI's
/// error shape carries this table's kind as its `kind` field (ADR-0745).
pub fn binding_error_metadata(error: &Error) -> (&'static str, &'static str) {
    match error {
        Error::UniquenessViolation { .. } => (
            "ConstraintVerificationFailed",
            "ConstraintVerificationFailed",
        ),
        Error::Type(_) | Error::InvalidArgumentType(_) | Error::TypeError(_) => {
            ("TypeError", "TypeError")
        }
        // ADR-0489: the DDL option/index-config argument rejections carry
        // Neo4j's `ArgumentError` class (its `Neo.ClientError.General.
        // InvalidArguments`). The run-time argument rejections carry the
        // same class under its `Statement.ArgumentError` code, so the
        // bindings' class name is one for both.
        Error::ArgumentError(_) | Error::ArgumentValue { .. } => ("ArgumentError", "ArgumentError"),
        Error::ParameterMissing(_) => ("ParameterMissing", "ParameterMissing"),
        // The ADR-0307 typed variants keep the classes their legacy
        // renderings had: division/modulo by zero were `Type`, rounding was
        // a nameless `Execution` token, an unknown database the
        // `DatabaseNotFound:` CE token, cancellation a bare `Execution`.
        Error::Arithmetic(ArithmeticFailure::DivisionByZero | ArithmeticFailure::ModuloByZero) => {
            ("TypeError", "TypeError")
        }
        Error::Arithmetic(ArithmeticFailure::RoundingNecessary) | Error::Cancelled => {
            ("SemanticError", "SemanticError")
        }
        // The statement deadline (ADR-0692) keeps the cancellation's TCK
        // class but names its own kind, so the DB-API surfaces can raise
        // their operational error for it.
        Error::TimedOut { .. } => ("StatementTimeout", "SemanticError"),
        Error::DatabaseNotFound { .. } => ("DatabaseNotFound", "DatabaseNotFound"),
        Error::Conflict => ("WriteConflict", "SemanticError"),
        // The capacity family — the graph cap, the expression cap and the
        // per-record WAL payload cap (ADR-0494) — is the one memory-limit
        // class.
        Error::Capacity { .. } => ("MemoryLimitExceeded", "ArgumentError"),
        Error::ResourceLimit { .. } => ("ResourceLimitExceeded", "ClientError"),
        Error::Storage(_) | Error::Io(_) | Error::Locked(_) => ("StorageError", "SemanticError"),
        Error::Internal(_) => (INTERNAL_ERROR_KIND, INTERNAL_ERROR_KIND),
        // The typed procedure-not-found (ADR-0138) carries the fine kind and
        // the `ProcedureError` TCK class live Neo4j reports for an
        // unregistered procedure (ADR-0565); its Bolt code is unchanged.
        Error::ProcedureNotFound { .. } => ("ProcedureNotFound", "ProcedureError"),
        // A registered call failing its own signature at runtime carries
        // live's `ProcedureCallFailed` kind and the `ProcedureError` TCK
        // class live reports for it (probed 2026-11-20 on 2026.10.1).
        Error::ProcedureCall(_) => ("ProcedureCallFailed", "ProcedureError"),
        // The typed creation condition (ADR-0116 §9) keeps the legacy
        // constraint-verification class every creation over violating data
        // has always reported; only its GQLSTATUS moves.
        Error::ConstraintCreationFailed { .. } => (
            "ConstraintVerificationFailed",
            "ConstraintVerificationFailed",
        ),
        Error::Syntax(s) => still_stringly_class(s, NestedErrorClass::SyntaxError),
        Error::Semantic(s) | Error::Execution(s) => {
            still_stringly_class(s, NestedErrorClass::SemanticError)
        }
    }
}

/// The bindings' class for a still-stringly variant: the payload's nested
/// class through the one canonical scan (ADR-0502 §2) — the same helper the
/// engine's `error_info` reads — falling back to the variant's own class. A
/// schema/DDL condition token carries no class of its own (`binding_class`
/// is `None`), so it keeps the variant fallback.
fn still_stringly_class(payload: &str, fallback: NestedErrorClass) -> (&'static str, &'static str) {
    let class = nested_error_class(payload)
        .and_then(NestedErrorClass::binding_class)
        .unwrap_or_else(|| fallback.as_str());
    (class, class)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    #[test]
    fn binding_wire_adapter_preserves_rows_and_stats_shape() {
        let db = Database::open(":memory:").unwrap();
        let mut c = db.connect().unwrap();
        let result = c.query("CREATE (:N {v: 1}) RETURN 7 AS n").unwrap();
        let wire = query_result_to_wire(&result).unwrap();
        assert_eq!(wire["columns"], serde_json::json!(["n"]));
        assert_eq!(wire["rows"][0]["n"], 7);
        assert_eq!(wire["stats"]["nodes_created"], 1);
        assert_eq!(wire["stats"]["indexes_added"], 0);
        assert_eq!(wire["stats"]["constraints_removed"], 0);
    }

    /// The counters are invariantly non-negative, so the i64 → u64 boundary
    /// states that instead of clamping: a counter that ever went negative is
    /// a contract break and fails loudly here rather than reporting a
    /// silent 0.
    #[test]
    #[should_panic(expected = "update counters are non-negative")]
    fn wire_stats_reject_a_negative_counter() {
        let stats = QueryStats {
            nodes_created: -1,
            ..QueryStats::default()
        };
        query_stats_to_wire(&stats);
    }

    /// ADR-0309: the wire snapshot reports the engine's schema DDL counters
    /// (an `IF [NOT] EXISTS` no-op counts 0, a constraint's backing index is
    /// not an index) and Neo4j's update counters: labels per node, one
    /// property write per write (a removal or an overwrite counts once), and
    /// nothing for what a delete takes with it.
    #[test]
    fn wire_stats_are_neo4j_update_counters_and_schema_ddl() {
        let db = Database::open(":memory:").unwrap();
        let mut c = db.connect().unwrap();
        let wire = |c: &mut crate::Connection, q: &str| {
            query_stats_to_wire(&c.query(q).unwrap_or_else(|e| panic!("{q}: {e}")).stats)
        };
        assert_eq!(
            wire(&mut c, "CREATE INDEX i FOR (n:N) ON (n.p)").indexes_added,
            1
        );
        assert_eq!(
            wire(&mut c, "CREATE INDEX i IF NOT EXISTS FOR (n:N) ON (n.p)").indexes_added,
            0
        );
        assert_eq!(wire(&mut c, "DROP INDEX i").indexes_removed, 1);
        assert_eq!(wire(&mut c, "DROP INDEX i IF EXISTS").indexes_removed, 0);
        let unique = wire(
            &mut c,
            "CREATE CONSTRAINT u FOR (n:N) REQUIRE n.k IS UNIQUE",
        );
        assert_eq!((unique.constraints_added, unique.indexes_added), (1, 0));
        let dropped = wire(&mut c, "DROP CONSTRAINT u");
        assert_eq!(
            (dropped.constraints_removed, dropped.indexes_removed),
            (1, 0)
        );
        let create = wire(&mut c, "CREATE (:A {a: 1, b: 2})-[:R {w: 1}]->(:A)");
        assert_eq!((create.labels_added, create.properties_set), (2, 3));
        let set = wire(
            &mut c,
            "MATCH (n:A) WHERE n.a = 1 SET n:X, n.a = 2, n.c = 3 REMOVE n.b",
        );
        assert_eq!((set.labels_added, set.properties_set), (1, 3));
        assert_eq!(wire(&mut c, "MATCH (n:X) REMOVE n:X").labels_removed, 1);
        let delete = wire(&mut c, "MATCH (n:A) DETACH DELETE n");
        assert_eq!((delete.nodes_deleted, delete.relationships_deleted), (2, 1));
        assert_eq!((delete.labels_removed, delete.properties_set), (0, 0));
    }

    #[test]
    fn binding_error_metadata_maps_dbapi_classes() {
        assert_eq!(
            binding_error_metadata(&Error::syntax("bad query")),
            ("SyntaxError", "SyntaxError")
        );
        assert_eq!(
            binding_error_metadata(&Error::parameter_missing("x")),
            ("ParameterMissing", "ParameterMissing")
        );
        // ADR-0565: an unregistered procedure is the `ProcedureError` class
        // live reports; the fine kind names the missing procedure.
        assert_eq!(
            binding_error_metadata(&Error::procedure_not_found("dbms.noSuchProc")),
            ("ProcedureNotFound", "ProcedureError")
        );
        // A registered call failing its own signature at runtime carries
        // live's `ProcedureCallFailed` kind under the same class (probed
        // 2026-11-20 on 2026.10.1).
        assert_eq!(
            binding_error_metadata(&Error::procedure_call(
                "Invalid call signature for Between: Provided input was \
                 [String(\"abc\"), String(\"def\")]"
            )),
            ("ProcedureCallFailed", "ProcedureError")
        );
        assert_eq!(
            binding_error_metadata(&Error::execution("ConstraintVerificationFailed: duplicate")),
            (
                "ConstraintVerificationFailed",
                "ConstraintVerificationFailed"
            )
        );
        // ADR-0489: the typed argument class is Neo4j's `ArgumentError`,
        // not the `SemanticError` its Display prefix would suggest.
        assert_eq!(
            binding_error_metadata(&Error::argument_error("InvalidIndexConfig")),
            ("ArgumentError", "ArgumentError")
        );
        // ADR-0494: the whole capacity family — the WAL payload cap
        // included — is the one memory-limit kind, never the
        // `StorageError` class the WAL refusal carried pre-reclassification.
        assert_eq!(
            binding_error_metadata(&Error::capacity_wal_payload(
                67_108_865,
                Error::WAL_PAYLOAD_CAP_BYTES
            )),
            ("MemoryLimitExceeded", "ArgumentError")
        );
        // The schema/DDL condition tokens carry a GQLSTATUS but no class of
        // their own: the bindings keep the fallback class, so the class
        // vocabulary is unchanged.
        assert_eq!(
            binding_error_metadata(&Error::semantic("ConstraintAlreadyExists")),
            ("SemanticError", "SemanticError")
        );
        assert_eq!(
            binding_error_metadata(&Error::execution("IndexDoesNotExist: idx")),
            ("SemanticError", "SemanticError")
        );
        // The creation failure keeps the legacy constraint-verification
        // class the creation-over-violating-data errors always reported.
        assert_eq!(
            binding_error_metadata(&Error::semantic(
                "ConstraintCreationFailed: ConstraintValidationFailed: `c` property type"
            )),
            (
                "ConstraintVerificationFailed",
                "ConstraintVerificationFailed"
            )
        );
    }

    /// ADR-0307: each new typed variant classifies exactly as the stringly
    /// error it replaced did.
    #[test]
    fn binding_error_metadata_keeps_the_legacy_class_of_adr_0307_variants() {
        let cases = [
            (
                Error::arithmetic(ArithmeticFailure::DivisionByZero),
                Error::ty("/ by zero"),
            ),
            (
                Error::arithmetic(ArithmeticFailure::ModuloByZero),
                Error::ty("% by zero"),
            ),
            (
                Error::arithmetic(ArithmeticFailure::RoundingNecessary),
                Error::execution("ArithmeticError: rounding necessary"),
            ),
            (
                Error::database_not_found("nosuchdb"),
                Error::semantic("DatabaseNotFound: Graph not found: nosuchdb"),
            ),
            (Error::cancelled(), Error::execution("query cancelled")),
        ];
        for (typed, legacy) in cases {
            assert_eq!(
                binding_error_metadata(&typed),
                binding_error_metadata(&legacy),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn binding_error_metadata_prefers_nested_specific_names() {
        // The executor nests typed details inside outer messages; the nested
        // `Name:` token wins over the outer variant default for the
        // still-stringly constraint classes.
        assert_eq!(
            binding_error_metadata(&Error::semantic(
                "outer context: ConstraintVerificationFailed: duplicate key"
            )),
            (
                "ConstraintVerificationFailed",
                "ConstraintVerificationFailed"
            )
        );
        assert_eq!(
            binding_error_metadata(&Error::semantic("outer: ConstraintValidationFailed: bad")),
            (
                "ConstraintVerificationFailed",
                "ConstraintVerificationFailed"
            )
        );
        // A well-formed reference to an absent entity reports live's class.
        assert_eq!(
            binding_error_metadata(&Error::execution("EntityNotFound: no such database")),
            ("EntityNotFound", "EntityNotFound")
        );
        // The typed type-error/parameter classes classify from the variant,
        // wherever the detail text goes.
        assert_eq!(
            binding_error_metadata(&Error::invalid_argument_type("q")),
            ("TypeError", "TypeError")
        );
        assert_eq!(
            binding_error_metadata(&Error::type_error("q")),
            ("TypeError", "TypeError")
        );
        assert_eq!(
            binding_error_metadata(&Error::parameter_missing("p")),
            ("ParameterMissing", "ParameterMissing")
        );
        // The Type variant itself classifies as TypeError.
        assert_eq!(
            binding_error_metadata(&Error::ty("EntityNotFound: x")),
            ("TypeError", "TypeError")
        );
    }

    /// A stringly error whose text merely resembles a typed class's
    /// `Name:` token keeps its own variant's generic class: classification
    /// comes from the type, never from rendered text.
    #[test]
    fn binding_error_metadata_ignores_lookalike_tokens_in_strings() {
        assert_eq!(
            binding_error_metadata(&Error::execution("while running: InvalidArgumentType: q")),
            ("SemanticError", "SemanticError")
        );
        assert_eq!(
            binding_error_metadata(&Error::execution("nested ParameterMissing: p")),
            ("SemanticError", "SemanticError")
        );
        assert_eq!(
            binding_error_metadata(&Error::syntax("TypeError: not the typed class")),
            ("SyntaxError", "SyntaxError")
        );
        // Engine-internal failures (ADR-0259 worker spawn/panic) classify as
        // InternalError and never reach the name scan.
        assert_eq!(
            binding_error_metadata(&Error::internal("query worker thread panicked: boom")),
            ("InternalError", "InternalError")
        );
    }

    /// Every CE-text formatter (ADR-0116 §9, ADR-0117 §6) produces an error
    /// whose `"<Kind>:"` token the bindings recover as the kind name.
    #[test]
    fn binding_error_metadata_recovers_ce_message_kinds() {
        use relate_core::ce_messages as ce;
        let cases: &[(Error, &'static str)] = &[
            (
                ce::unsupported_administration_command("CREATE DATABASE foo"),
                "UnsupportedAdministrationCommand",
            ),
            (ce::graph_not_found("movies"), "DatabaseNotFound"),
            (
                ce::composite_only_graph_function("graph.byName('neo4j')"),
                "SemanticError",
            ),
            // CE's class for 42NA5 is Statement.SyntaxError (fixture
            // `multi_graph_union`), and its message carries no class tag.
            (ce::multiple_graphs("system"), "SyntaxError"),
            (
                ce::element_id_no_namespace("4:00000000-0000-0000-0000-000000000000:n1"),
                "SemanticError",
            ),
            (ce::unsupported_system_clauses("MATCH"), "SemanticError"),
            // The 2026-11-04 ADR-0116 completions: the §4 composability
            // text is a SemanticError like the 42N17 family it completes;
            // the 42N79 auto-routing rejection is a Syntax error whose
            // UseClauseWithAdministrationCommand kind token is not a
            // nested-class name, so it reports the class-level spelling
            // (the tck_class the harness's 42N79 mapping enforces).
            (
                ce::clauses_not_allowed_on_system_database("WITH"),
                "SemanticError",
            ),
            (ce::use_clause_with_administration_command(), "SyntaxError"),
            (ce::system_ontologies_not_queryable(), "SemanticError"),
            (ce::read_only_write(), "WriteOnReadOnlyAccessDatabase"),
            // ADR-0649's committed-source write policy: a statement-level
            // semantic rejection, the read-only twin's class.
            (ce::committed_ontology_immutable(), "SemanticError"),
            (ce::alter_unknown_database("movies"), "DatabaseNotFound"),
            (ce::database_does_not_exist("movies"), "DatabaseNotFound"),
            (ce::namespace_change_in_transaction(), "TransactionError"),
        ];
        for (error, kind) in cases {
            assert_eq!(
                binding_error_metadata(error),
                (*kind, *kind),
                "wrong metadata for {error}"
            );
        }
    }
}
