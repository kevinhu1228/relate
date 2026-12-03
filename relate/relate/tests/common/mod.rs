//! Helpers shared across the `relate` integration-test crates (each
//! file directly under `tests/` is its own crate; this module holds the
//! general-purpose helpers they share, and one submodule per family):
//! `builtin_arguments` (the statically-typed builtin-argument suites'
//! compile-time-rejection assertion), `ce_errors` (the pinned CE error
//! texts), `ontology` (the `ontology`
//! preview opt-in and the `db.ontology.*` document helpers), `store` (WAL
//! segment readers, the frame encoder, the crash-seeded store fixtures,
//! the test-store open policy), `checkpoint` (the ADR-0120 format-marker
//! assertion), `env_seam` (the reentrant lock every env pin and test
//! store open runs under), `show_variants` (the CIP-275 display-variant
//! fixtures), `fulltext` (the fulltext family's scaffolding), `companion`
//! (the vector companion's test switch), `plan` (the plan-tree probes) and
//! `vector` (the vector-SEARCH statement fixtures). Callers name the
//! submodule (`common::store::opts`); nothing is re-exported here.
//!
//! Each including test crate uses a different subset of these helpers, so
//! the ones it does not use would warn as dead code — allow it module-wide.
#![allow(dead_code)]

pub mod builtin_arguments;
pub mod ce_errors;
pub mod checkpoint;
pub mod companion;
pub mod env_seam;
pub mod fulltext;
pub mod ontology;
pub mod plan;
pub mod show_variants;
pub mod store;
pub mod vault;
pub mod vector;

use std::collections::BTreeMap;

/// The ADR-0209 bulk-batch env seam for tests: forces (or disables)
/// batching on small graphs by setting `RELATE_BULK_BATCH_THRESHOLD` /
/// `RELATE_BULK_BATCH_BUDGET`, which the store reads once at open — hold
/// the guard across the open (labs263_bulk_writes, rel8_2023_correctness).
/// The limits are process-global env vars, so every BatchEnv user holds
/// the env-seam window for its span, and the window's own drop restores
/// the prior values, not a hard removal, while the seam is still held.
pub struct BatchEnv {
    _window: env_seam::EnvSeamWindow,
}

impl BatchEnv {
    /// Force batching: threshold 50 estimated touched entities, budget
    /// 100 per batch.
    pub fn forced() -> Self {
        Self::pinned("50", "100")
    }

    /// Effectively disable batching: both knobs pinned far past any
    /// fixture's size.
    pub fn disabled() -> Self {
        Self::pinned("100000000", "100000000")
    }

    /// The one constructor — the seam window pinning both knobs; the
    /// public pair differs only in its literals.
    fn pinned(threshold: &str, budget: &str) -> Self {
        Self {
            _window: env_seam::EnvSeamWindow::pin(&[
                ("RELATE_BULK_BATCH_THRESHOLD", threshold),
                ("RELATE_BULK_BATCH_BUDGET", budget),
            ]),
        }
    }
}

pub fn err_text<T>(result: relate::Result<T>) -> String {
    // `err().expect` over `unwrap_err`: no `T: Debug` bound, so callers
    // never force-fit their Ok type.
    result.err().expect("expected an error").to_string()
}

/// The statement-side expression for a string of `n` ASCII characters —
/// the big-string idiom the index-key-size tests build their repros from
/// (ADR-0764). One home for every relate-crate test that needs it; the
/// executor crate's own tests keep a local spelling (a cross-crate
/// helper for one `format!` line is more machinery than duplication).
pub fn chars(n: usize) -> String {
    format!("reduce(s = '', i IN range(1, {n}) | s + 'x')")
}

/// The shared opt-in of the gated-connection fixtures, delegating to the
/// one workspace home (the `Once` keeps the set_var + open pair atomic
/// against sibling threads -- a per-connection `set_var` races a sibling
/// thread's in-flight `Database::open`, the round-13 stellar F-13-4
/// hazard).
pub fn set_preview_once(features: &str) {
    relate_test_support::preview::set_preview_once(features);
}

/// Assert that `query` fails closed with the authored preview-gate error for
/// `feature` (ADR-0371) — the one closed-side assertion every gated-feature
/// test binary shares, over a caller-owned connection: the expected text
/// comes from [`relate_core::preview_feature_disabled_text`], the engine's
/// single source of the message, so no fixture re-spells it. Returns the
/// rendered error, so a caller pins further properties of the same run
/// instead of re-running the query.
pub fn assert_preview_closed_on(
    connection: &mut relate::Connection,
    feature: relate_core::PreviewFeature,
    query: &str,
) -> String {
    let expected = relate_core::preview_feature_disabled_text(feature);
    let error = connection
        .query(query)
        .expect_err("a gated feature must fail closed without the opt-in");
    let rendered = error.to_string();
    assert!(
        rendered.contains(&expected),
        "{query}: expected the authored preview error {expected:?}, got {rendered}"
    );
    rendered
}

/// [`assert_preview_closed_on`] on a fresh connection — the common case.
pub fn assert_preview_closed(feature: relate_core::PreviewFeature, query: &str) {
    assert_preview_closed_on(&mut connection(), feature, query);
}

/// A fresh connection on a fresh in-memory store, its session namespace set
/// to `namespace` — the shared starting point of the fixed-namespace
/// integration tests. The open goes through [`env_seam::open`], the one
/// seam-held open path.
pub fn connection_in(namespace: &str) -> relate::Connection {
    env_seam::open(":memory:", relate::OpenOptions::default())
        .connect_namespace(namespace)
        .unwrap()
}

/// [`connection_in`] on the default namespace — the shared starting point of
/// every other integration test.
pub fn connection() -> relate::Connection {
    connection_in(relate::Namespace::Neo4j.as_str())
}

/// The two-label graph the unit-body and COUNT-union suites run on:
/// `CREATE (:A), (:B)` — two nodes, so `db.labels()` yields two rows and
/// a two-arm driving-row count is 4.
pub fn ab_store() -> relate::Connection {
    let mut c = connection();
    run(&mut c, "CREATE (:A), (:B)");
    c
}

/// A fresh connection on a fresh in-memory store opened with `options`,
/// through [`env_seam::open`] like every other connection constructor here,
/// so the one documented test-store open path stays the only one.
pub fn connection_with(options: relate::OpenOptions) -> relate::Connection {
    env_seam::open(":memory:", options).connect().unwrap()
}

/// The gated suites' typed opt-in (ADR-0756): `OpenOptions` carrying
/// `features`, built from the registry's own fixture constructor — the
/// one construction every gated fixture shares, so a suite opts in by
/// naming only its feature list. A hidden scope's enabled path is opted
/// in the same way as a listed one's: through the typed option, never a
/// name-resolved source.
pub fn preview_options(features: &[relate::PreviewFeature]) -> relate::OpenOptions {
    let preview = features
        .iter()
        .fold(relate::PreviewFeatures::none(), |set, feature| {
            set.with_feature(*feature)
        });
    relate::OpenOptions {
        preview,
        ..Default::default()
    }
}

/// [`connection_with`] on [`preview_options`] — the gated suite's
/// connection in one call.
pub fn gated_connection(features: &[relate::PreviewFeature]) -> relate::Connection {
    connection_with(preview_options(features))
}

/// A fresh `Database` handle on a fresh in-memory store, for the tests
/// that need the handle itself (procedure registration, ADR-0116 §10) —
/// opened through `env_seam::open` like every connection constructor
/// here, so the one documented test-store open path stays the only one
/// and no test bypasses the seam for want of a fixture.
pub fn database() -> relate::Database {
    env_seam::open(":memory:", relate::OpenOptions::default())
}

/// A fresh connection on a workspace-capped in-memory store — the one
/// construction the pool-pin test files share, each filling only its own
/// limit.
pub fn workspace_capped(limit: u64) -> relate::Connection {
    connection_with(relate::OpenOptions {
        concurrent_logical_workspace_limit: Some(limit),
        ..Default::default()
    })
}

/// The per-allocation cap the streaming suites share: generous for a small
/// answer, impossible for the two-million-row input they generate.
pub const EXPRESSION_CAP: u64 = 1 << 20;

/// The catalog listing projections the counts-route and column-contract
/// suites share — one spelling of each statement (the shared facts' home),
/// so a change to a projection cannot leave one suite asserting the old
/// one.
pub const LABELS_QUERY: &str = "CALL db.labels() YIELD label RETURN label";
pub const TYPES_QUERY: &str =
    "CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType";

/// The large generated input those suites answer under the same cap — an
/// order of magnitude past the cap's answer.
pub const LARGE_INPUT: i64 = 2_000_000;

/// A fresh connection on an expression-budget-capped in-memory store —
/// the expression-cap twin of [`workspace_capped`], the one construction
/// the per-allocation memory-shape tests share, each filling only its own
/// limit.
pub fn expression_capped(limit: u64) -> relate::Connection {
    connection_with(relate::OpenOptions {
        expression_memory_limit: Some(limit),
        ..Default::default()
    })
}

/// The one typed decode of "the refusal is the expression allocation
/// cap": the statement must fail with the expression-capacity variant,
/// never matched off the rendered text.
pub fn refused_expression_cap(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    let error = refused_literal(conn, statement);
    assert!(
        matches!(
            &error,
            relate::Error::Capacity {
                kind: relate::CapacityKind::Expression,
                ..
            }
        ),
        "the statement must be refused on the expression cap: {error}"
    );
    error
}

/// The one typed decode of "the refusal is the workspace pool": the
/// statement must fail with the concurrent-logical-workspace limit, named
/// by its constant — never matched off the rendered text.
pub fn refused_workspace_limit(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    let error = refused_literal(conn, statement);
    assert!(
        matches!(
            &error,
            relate::Error::ResourceLimit { name, .. }
                if *name == relate::Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT
        ),
        "the statement must be refused on the workspace pool: {error}"
    );
    error
}

/// Build `statements` into a fresh store unlimited, then reopen it under
/// `pool` bytes of concurrent logical workspace. The memory-shape tests' one
/// fixture: the write batch holds its rows too, and that hold is not their
/// subject. The options-general form is [`reopened_with`].
pub fn reopened_under(pool: u64, statements: &[&str]) -> (tempfile::TempDir, relate::Connection) {
    reopened_with(
        relate::OpenOptions {
            concurrent_logical_workspace_limit: Some(pool),
            ..Default::default()
        },
        statements,
    )
}

/// Build `statements` into a fresh store unlimited, then reopen it under
/// `limit` bytes of per-allocation expression budget —
/// [`expression_capped`]'s reopen sibling, the one fixture for the
/// memory-shape tests whose capped meter is the expression budget on a
/// store the fixture itself builds.
pub fn reopened_expression_capped(
    limit: u64,
    statements: &[&str],
) -> (tempfile::TempDir, relate::Connection) {
    reopened_with(
        relate::OpenOptions {
            expression_memory_limit: Some(limit),
            ..Default::default()
        },
        statements,
    )
}

/// Build `statements` into a fresh store unlimited, then reopen it with
/// `options` — [`reopened_under`]'s general form, for the memory-shape
/// tests whose capped meter is not the workspace pool (the per-allocation
/// expression budget).
pub fn reopened_with(
    options: relate::OpenOptions,
    statements: &[&str],
) -> (tempfile::TempDir, relate::Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let uri = relate_test_support::uri(&path);
    {
        let build = env_seam::open(uri, relate::OpenOptions::default());
        let mut connection = build.connect().unwrap();
        for statement in statements {
            run(&mut connection, statement);
        }
    }
    let db = env_seam::open(uri, options);
    (dir, db.connect().unwrap())
}

/// The first column of every row, decoded by `decode`; a wrong kind panics
/// with the value. The one body behind the typed extractors below.
fn first_column_as<T>(
    result: &relate::QueryResult,
    what: &str,
    decode: impl Fn(&relate::Value) -> Option<T>,
) -> Vec<T> {
    result
        .rows
        .iter()
        .map(|row| {
            decode(&row[0]).unwrap_or_else(|| panic!("expected a {what} column, got {:?}", row[0]))
        })
        .collect()
}

/// The first column of every result row as a `String` — the shape the
/// title/name/note assertions of the SEARCH and procedure test crates all
/// spelled inline.
pub fn first_column_strings(result: &relate::QueryResult) -> Vec<String> {
    first_column_as(result, "string", |value| match value {
        relate::Value::String(text) => Some(text.to_string()),
        _ => None,
    })
}

/// The first column of every result row as a `bool`.
pub fn first_column_bools(result: &relate::QueryResult) -> Vec<bool> {
    first_column_as(result, "boolean", |value| match value {
        relate::Value::Bool(flag) => Some(*flag),
        _ => None,
    })
}

/// The first column of every result row as an `i64`.
pub fn first_column_ints(result: &relate::QueryResult) -> Vec<i64> {
    first_column_as(result, "integer", |value| match value {
        relate::Value::Int(number) => Some(*number),
        _ => None,
    })
}

/// [`run`] `query`, then its first column as `i64`s ([`first_column_ints`]).
pub fn column_ints(connection: &mut relate::Connection, query: &str) -> Vec<i64> {
    first_column_ints(&run(connection, query))
}

/// [`run`] `query`, then its first column as `String`s ([`first_column_strings`]).
pub fn column_strings(connection: &mut relate::Connection, query: &str) -> Vec<String> {
    first_column_strings(&run(connection, query))
}

/// The first column of every result row as a `Value` — the Value twin of
/// [`first_column_strings`], the shape the LABS-1584 gap-4 visibility
/// assertions spelled inline four times over.
pub fn first_column(result: &relate::QueryResult) -> Vec<relate::Value> {
    result.rows.iter().map(|row| row[0].clone()).collect()
}

/// One wire arg of the given plan node, spelled once for the suites that
/// read serialized args: the node's
/// serialized `args` map entry, cloned out — `None` when the producer
/// emitted no such key.
pub fn wire_arg(node: &relate::PlanNode, key: &str) -> Option<relate::Value> {
    let relate::Value::Map(map) = node.to_value() else {
        panic!("to_value is a map");
    };
    let Some(relate::Value::Map(args)) = map.get(relate_model::wire::plan_keys::ARGS) else {
        panic!("args is a map");
    };
    args.get(key).cloned()
}

/// Opens a fresh in-memory store with `RELATE_PATTERN_ENGINE` forced to
/// `engine` (ADR-0519). The switch is read once at open and the variable
/// is process-global, so the pin window keeps the set_var + open pair
/// atomic against sibling tests: a sibling's open must never read this
/// leg's value, and the open (through [`env_seam::open`], nested under
/// the pin) never reads a sibling's half-set pin.
pub fn open_with_engine(engine: &str) -> relate::Connection {
    let _env = env_seam::EnvSeamWindow::pin(&[("RELATE_PATTERN_ENGINE", engine)]);
    env_seam::open(":memory:", relate::OpenOptions::default())
        .connect()
        .unwrap()
}

/// Runs `body` once per forced pattern engine (the walker and the frontier
/// NFA), each on its own fresh store from [`open_with_engine`].
pub fn for_each_engine(mut body: impl FnMut(&str, &mut relate::Connection)) {
    for engine in ["walk", "nfa"] {
        let mut conn = open_with_engine(engine);
        body(engine, &mut conn);
    }
}

/// A fresh connection whose store carries one `IS UNIQUE` constraint:
/// `CREATE CONSTRAINT <constraint> FOR (n:<label>) REQUIRE n.<prop> IS UNIQUE`
/// — the shared scaffold `temporal_identity_split.rs` and
/// `constraint_numeric_equivalence.rs` each hand-rolled (F-4-18).
pub fn unique_constrained(constraint: &str, label: &str, prop: &str) -> relate::Connection {
    let mut c = connection();
    c.query(&format!(
        "CREATE CONSTRAINT {constraint} FOR (n:{label}) REQUIRE n.{prop} IS UNIQUE"
    ))
    .unwrap();
    c
}

/// One `:Person` and one `:City` — the two-label store the notification
/// tests' disjoint multi-pattern cartesian statements name.
pub fn two_label_store() -> relate::Connection {
    let mut conn = connection();
    conn.query("CREATE (:Person)").unwrap();
    conn.query("CREATE (:City)").unwrap();
    conn
}
/// The notification kinds of one result, in list order — the shared
/// helper of the notification test files.
pub fn kinds(result: &relate::QueryResult) -> Vec<relate_model::wire::NotificationKind> {
    result
        .notifications()
        .iter()
        .map(relate::Notification::kind)
        .collect()
}

/// The result's notifications of `kind`, in list order — the one
/// filter-by-kind spelling the notification test files share (Relate may
/// warn more than Neo4j, so tests assert on their target kind, never on
/// the whole list).
pub fn notifications_of_kind(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> Vec<&relate::Notification> {
    result
        .notifications()
        .iter()
        .filter(|notification| notification.kind() == kind)
        .collect()
}

/// Whether the result carries a notification of `kind` — the typed predicate
/// the notification test files share. The vocabulary is a typed enum
/// (ADR-0363), so tests discriminate by kind rather than by wire code.
pub fn has_notification(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> bool {
    !notifications_of_kind(result, kind).is_empty()
}

/// The result's one notification of `kind` — the guarded accessor for the
/// "exactly one notice, and it says X" shape. A count other than one panics
/// listing the whole notification list, so the failure names what the engine
/// raised instead of an index-out-of-bounds.
pub fn only_notification(
    result: &relate::QueryResult,
    kind: relate_model::wire::NotificationKind,
) -> &relate::Notification {
    let matches = notifications_of_kind(result, kind);
    match matches.as_slice() {
        [only] => only,
        _ => panic!(
            "expected exactly one {kind:?} notification, got {}: {:?}",
            matches.len(),
            result.notifications()
        ),
    }
}

/// `Value::List` from a Rust vec (F-1-4: one definition — the three test
/// files that each copied it now share this one).
pub fn list(values: Vec<relate::Value>) -> relate::Value {
    relate::Value::List(values.into())
}

/// The `BTreeMap` parameter map the integration tests pass to
/// `query_with_params`, from `(name, value)` pairs (the hoisted twin of the
/// `params` helper `bytes_value.rs` and `parameter_missing.rs` each carried;
/// ADR-0335's round-1 stellar nit).
pub fn params(entries: &[(&str, relate::Value)]) -> BTreeMap<String, relate::Value> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

/// The `(id, score bits)` rows a vector SEARCH returns, in answer order —
/// the vector suites' one answer reader (the `answer` helper each used to
/// copy), so the row shape and the panic text live once.
pub fn answer(
    c: &mut relate::Connection,
    statement: &str,
    p: &BTreeMap<String, relate::Value>,
) -> Vec<(i64, u64)> {
    run_with_params(c, statement, p.clone())
        .rows
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (relate::Value::Int(id), relate::Value::Float(score)) => (*id, score.to_bits()),
            other => panic!("a SEARCH row yields an int id and a float score, got {other:?}"),
        })
        .collect()
}

/// The exact `Value` scan's answer at `c`'s snapshot: an unrelated
/// uncommitted write makes the cached serve paths (the companion and the
/// matrix) decline, then the transaction rolls back. The oracle every
/// differential suite compares a cached answer against.
pub fn declined_answer(
    c: &mut relate::Connection,
    statement: &str,
    p: &BTreeMap<String, relate::Value>,
) -> Vec<(i64, u64)> {
    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    let rows = answer(c, statement, p);
    c.rollback().unwrap();
    rows
}

/// A temporal DATE value built from its ISO text — the bound-parameter
/// fixture the boolean-operand and `keys()` suites share, so the
/// constructor spelling and its `expect` live once.
pub fn date_value(text: &str) -> relate::Value {
    relate_core::temporal::construct_named("date", &[relate::Value::String(text.into())])
        .expect("the fixture text parses")
}

/// A DURATION value built from its ISO text — [`date_value`]'s duration
/// twin, the bound-parameter fixture the unary-minus suite reads.
pub fn duration_value(text: &str) -> relate::Value {
    relate_core::temporal::construct_named("duration", &[relate::Value::String(text.into())])
        .expect("the fixture text parses")
}

/// The `file://` URL of a local path, as the `LOAD CSV` local-file policy
/// expects it. `tempfile` gives an absolute path (`/tmp/...` or `C:\...`):
/// the URL is `file:///tmp/...` or `file:///C:/...`, with no authority and
/// no backslashes — the policy rejects a drive path that keeps one.
pub fn local_file_url(path: &std::path::Path) -> String {
    let path = path.to_str().unwrap().replace('\\', "/");
    format!("file:///{}", path.trim_start_matches('/'))
}

/// A Cypher MAP `Value` from `(key, value)` pairs — the value-side twin of
/// [`params`], shared by the DDL and value-operator tests that assert on
/// map results or pass maps as parameters.
pub fn map(entries: &[(&str, relate::Value)]) -> relate::Value {
    relate::Value::map(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect::<relate::ValueMap>(),
    )
}

/// The empty Cypher MAP: `map(&[])`.
pub fn empty_map() -> relate::Value {
    map(&[])
}

/// The one runner that requires `statement` to fail: `params` is always
/// passed through `query_with_params` (an empty map *is* the parameterless
/// call — `Connection::query` is exactly `query_with_params(cypher,
/// BTreeMap::new())`), so the class tables and the rejection assertions share
/// one run instead of each forking on an empty map.
pub fn refused(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
) -> relate::Error {
    // Statement-labelled, so a class table that iterates statements names
    // the one that unexpectedly succeeded.
    conn.query_with_params(statement, params)
        .err()
        .unwrap_or_else(|| panic!("`{statement}` unexpectedly succeeded"))
}

/// The openCypher TCK error *class* the language bindings expose for
/// `statement`'s failure (the `tck_class` slot of
/// [`relate::binding_error_metadata`]; the finer `kind` is not
/// returned). The one spelling the DDL class tables read.
pub fn error_class(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
) -> &'static str {
    binding_class_of(&refused(conn, statement, params))
}

/// The openCypher binding class of a raised error — the one
/// `binding_error_metadata(...).1` read in this module, which [`error_class`]
/// returns and [`assert_error_class`] asserts.
fn binding_class_of(error: &relate::Error) -> &'static str {
    relate::binding_error_metadata(error).1
}

/// The class of `statement` run without parameters (the literal
/// spellings) — the no-params half of [`error_class`], so the class-table
/// files share one default instead of each wrapping it again.
pub fn error_class_literal(conn: &mut relate::Connection, statement: &str) -> &'static str {
    binding_class_of(&refused_literal(conn, statement))
}

/// The refusal [`refused`] raises for a statement with no parameters: the
/// no-params half of the pair, so a caller that only needs the error (a
/// message assertion) names the statement on the unexpected-success path
/// exactly like the class tables do.
pub fn refused_literal(conn: &mut relate::Connection, statement: &str) -> relate::Error {
    refused(conn, statement, BTreeMap::new())
}

/// The one assertion for a statement a CE rule must refuse: the error text
/// ends with the rule's pinned suffix (the class token included) and the
/// binding reports the matching class. The three plan-based namespace gates
/// share it, so a shape's expectation is one `(statement, suffix, class)`
/// row rather than a hand-rolled block per test. The error is returned for
/// a caller asserting a further facet (its GQLSTATUS) on the same run.
pub fn assert_ce_rejection(
    conn: &mut relate::Connection,
    statement: &str,
    expected_suffix: &str,
    expected_class: &str,
) -> relate::Error {
    assert_ce_rejection_with_params(
        conn,
        statement,
        BTreeMap::new(),
        expected_suffix,
        expected_class,
    )
}

/// [`assert_ce_rejection`] with a parameter map: the one body both spellings
/// share, so a parameterized rejection is still one
/// `(statement, params, suffix, class)` row (an empty map is the
/// parameterless call — `Connection::query` is exactly
/// `query_with_params(cypher, BTreeMap::new())`).
pub fn assert_ce_rejection_with_params(
    conn: &mut relate::Connection,
    statement: &str,
    params: BTreeMap<String, relate::Value>,
    expected_suffix: &str,
    expected_class: &str,
) -> relate::Error {
    // One execution, both facets: the error the statement produced, not a
    // second run of the same statement for its class. The class facet is
    // [`assert_error_class`]'s, so this module reads the class slot in one
    // place.
    let error = refused(conn, statement, params);
    let text = error.to_string();
    assert!(
        text.ends_with(expected_suffix),
        "wrong outcome for {statement:?}: {text:?} does not end with {expected_suffix:?}"
    );
    assert_error_class(&error, expected_class, statement);
    error
}

/// Assert `error` carries `expected` as its openCypher binding class — the
/// assertion every class check in this module delegates to, so the named
/// wrappers below spell a class name and the expectation label they report.
/// `context` is the statement (or other label) the failure message names, so
/// a failing class check reports what ran, not only what came back.
pub fn assert_error_class(error: &relate::Error, expected: &str, context: &str) {
    assert_eq!(binding_class_of(error), expected, "{context}: {error}");
}

/// Assert `error` carries the `ArgumentError` class (Neo4j's
/// `Neo.ClientError.General.InvalidArguments`).
pub fn assert_argument_error(error: &relate::Error) {
    assert_error_class(error, "ArgumentError", "expected an ArgumentError");
}

/// Assert `error` carries the `SyntaxError` class (Neo4j's
/// `Neo.ClientError.Statement.SyntaxError`).
pub fn assert_syntax_error(error: &relate::Error) {
    assert_error_class(error, "SyntaxError", "expected a SyntaxError");
}

/// Builds a string value for row assertions.
pub fn string(value: &str) -> relate::Value {
    relate::Value::String(value.into())
}

/// Builds an integer value for row assertions — the one canonical spelling;
/// the per-crate `int` copies it replaced are gone.
pub fn int(value: i64) -> relate::Value {
    relate::Value::Int(value)
}

/// A `Value::List` of `Value::String` — the one canonical spelling of a
/// list-of-strings expectation (the hoisted twin of `uuid_label_predicates`'
/// `labels` and `schema_procedures`' `strings`; F-1-53).
pub fn strings(values: &[&str]) -> relate::Value {
    list(values.iter().map(|value| string(value)).collect())
}

/// A `Value::List` of `Value::Int` — the list-of-integers twin of
/// [`strings`].
pub fn ints(values: &[i64]) -> relate::Value {
    list(
        values
            .iter()
            .map(|value| relate::Value::Int(*value))
            .collect(),
    )
}

/// A `Value::List` of `Value::Float` — the float twin of [`strings`] and
/// [`ints`], the canonical spelling of an embedding-list expectation
/// (the compat-callables suite's `db.create.set*VectorProperty` rows).
pub fn floats(values: &[f64]) -> relate::Value {
    list(
        values
            .iter()
            .map(|value| relate::Value::Float(*value))
            .collect(),
    )
}

/// The A/B/C `p1`-valued store the comprehension pipe suites share —
/// one node per label, so label filters and disjunctions have distinct
/// rows to answer with.
pub fn abc_store() -> relate::Connection {
    let mut c = connection();
    c.query("CREATE (:A {p1: 'a'}), (:B {p1: 'b'}), (:C {p1: 'c'})")
        .unwrap();
    c
}

/// The first cell of a one-row query, as the STRING it must be — the
/// one toString-extraction helper the temporal integration tests share.
pub fn text(conn: &mut relate::Connection, query: &str) -> String {
    match scalar_one(conn, query) {
        relate::Value::String(value) => value.to_string(),
        other => panic!("{query}: expected a STRING, got {other:?}"),
    }
}

/// Runs `query`, which must succeed.
pub fn run(connection: &mut relate::Connection, query: &str) -> relate::QueryResult {
    connection
        .query(query)
        .unwrap_or_else(|e| panic!("query failed: {e}\n{query}"))
}

/// [`run`] with a parameter map — the `query_with_params` twin, so the
/// parameterized suites share one runner instead of each carrying a
/// bespoke unwrap closure.
pub fn run_with_params(
    connection: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, relate::Value>,
) -> relate::QueryResult {
    connection
        .query_with_params(query, params)
        .unwrap_or_else(|e| panic!("query failed: {e}\n{query}"))
}

/// The rows of `query`, which must succeed.
pub fn rows(connection: &mut relate::Connection, query: &str) -> Vec<Vec<relate::Value>> {
    run(connection, query).rows
}

/// The first cell of the first row of `query`, e.g. a `count(…)`.
pub fn scalar(connection: &mut relate::Connection, query: &str) -> relate::Value {
    rows(connection, query).remove(0).remove(0)
}

/// Asserts `rows` contains exactly one row and returns it — the one home of
/// the single-row policy for [`scalar_one`], [`row`], and [`row_with_params`].
fn take_single_row(mut rows: Vec<Vec<relate::Value>>, query: &str) -> Vec<relate::Value> {
    assert_eq!(rows.len(), 1, "{query}: expected one row");
    rows.remove(0)
}

/// [`scalar`], but asserts the query returns exactly one row.
pub fn scalar_one(connection: &mut relate::Connection, query: &str) -> relate::Value {
    take_single_row(rows(connection, query), query).remove(0)
}

/// The single-row integer `count(…)` of `query`, which must succeed.
pub fn count(connection: &mut relate::Connection, query: &str) -> i64 {
    scalar_one(connection, query)
        .as_int()
        .unwrap_or_else(|| panic!("{query}: expected an integer scalar"))
}

/// Every column of the exactly-one row (the all-columns twin of
/// `scalar_one`) — the shared extractor the comparison and temporal test
/// files had each copied (F-1-11, F-1-12 and F-1-50).
pub fn row(connection: &mut relate::Connection, query: &str) -> Vec<relate::Value> {
    take_single_row(rows(connection, query), query)
}

/// [`row`] with a parameter map — the `query_with_params` twin.
pub fn row_with_params(
    connection: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, relate::Value>,
) -> Vec<relate::Value> {
    take_single_row(run_with_params(connection, query, params).rows, query)
}

/// Run one comparison-case table: each tuple is `(a, b, eq, lt, gt,
/// distinct)`, and the one query shape asserts all four answers at once
/// (hoisted from `comparison_semantics.rs`; F-1-54).
pub fn assert_comparison_cases(
    c: &mut relate::Connection,
    cases: &[(&str, &str, bool, bool, bool, i64)],
) {
    for &(a, b, eq, lt, gt, distinct) in cases {
        let query = format!(
            "WITH {a} AS a, {b} AS b UNWIND [a, b] AS x \
             RETURN a = b AS eq, a < b AS lt, a > b AS gt, count(DISTINCT x) AS dc"
        );
        assert_eq!(
            row(c, &query),
            vec![
                relate::Value::Bool(eq),
                relate::Value::Bool(lt),
                relate::Value::Bool(gt),
                relate::Value::Int(distinct)
            ],
            "{a} vs {b}"
        );
    }
}

/// The error text of a `unique` or `key` violation of constraint `name`
/// (ADR-0172).
pub fn uniqueness(name: &str) -> String {
    format!("semantic error: ConstraintValidationFailed: `{name}` uniqueness")
}

/// The error text of a missing `key` or `exists` property of constraint
/// `name` (ADR-0172).
pub fn requires(name: &str) -> String {
    format!("semantic error: ConstraintValidationFailed: `{name}` requires properties")
}

/// The error text of a `propertyType` violation of constraint `name`
/// (ADR-0172).
pub fn property_type(name: &str) -> String {
    format!("semantic error: ConstraintValidationFailed: `{name}` property type")
}

/// The error text of a constraint *creation* failure over violating data
/// (ADR-0172): the creation condition wraps the violation's own *rendered*
/// text. The two builders above disagree on the rendering — a `Semantic`
/// payload carries the `semantic error: ` prefix and an `Execution` one
/// does not — so the prefix is stripped where present and re-applied once
/// under the creation condition.
pub fn creation_failure(violation: String) -> String {
    let detail = violation
        .strip_prefix("semantic error: ")
        .unwrap_or(&violation);
    format!("semantic error: ConstraintCreationFailed: {detail}")
}

/// A `YIELD` of a column the procedure does not produce must fail
/// validation with an `UnknownProcedureOutput` error naming the column.
pub fn assert_unknown_output_fails(query: &str, unknown_column: &str) {
    let mut connection = connection();
    let error = connection.query(query).unwrap_err();
    assert!(
        error.to_string().contains("UnknownProcedureOutput"),
        "error should be an unknown-output validation error, got: {error}"
    );
    assert!(
        error.to_string().contains(unknown_column),
        "error should name the unknown column `{unknown_column}`, got: {error}"
    );
}
