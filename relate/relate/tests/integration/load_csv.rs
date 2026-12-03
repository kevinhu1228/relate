use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use relate::{CsvRemote, Database, Error, OpenOptions, RemoteFailure, Value};

use crate::common;
use common::local_file_url;

fn options(root: &Path, limit: Option<u64>) -> OpenOptions {
    OpenOptions {
        load_csv_dir: Some(root.to_path_buf()),
        load_csv_max_bytes: limit,
        mode: relate::OpenMode::Writable,
        ..OpenOptions::default()
    }
}

fn csv(db: &Database, source: &str) -> Result<Vec<Vec<Value>>, Error> {
    let mut conn = db.connect().unwrap();
    conn.query_with_params(
        "LOAD CSV FROM $src AS row RETURN row",
        BTreeMap::from([("src".into(), Value::String(source.into()))]),
    )
    .map(|r| r.rows)
}

fn assert_remote_not_enabled(db: &Database, source: &str) {
    let error = csv(db, source).unwrap_err();
    assert_eq!(
        error,
        Error::execution("LOAD CSV remote sources are not enabled")
    );
    assert!(!error.to_string().contains(source));
}

fn assert_unavailable(db: &Database, source: &str) {
    let error = csv(db, source).unwrap_err();
    assert_eq!(error, Error::execution("LOAD CSV file unavailable"));
    assert!(!error.to_string().contains(source));
}

#[test]
fn default_denies_existing_local_files_and_fixture_is_canned() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.csv");
    fs::write(&path, "secret\n").unwrap();
    let db = Database::open(":memory:").unwrap();
    assert_unavailable(&db, path.to_str().unwrap());
    assert_unavailable(&db, &local_file_url(&path));
    assert_unavailable(&db, "file:///etc/passwd");
    assert_remote_not_enabled(&db, "https://other.example/data.csv");
    let rows = csv(&db, "https://data.neo4j.com/bands/artists.csv").unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0][0],
        Value::List(
            vec![
                Value::String("1".into()),
                Value::String("ABBA".into()),
                Value::String("1992".into())
            ]
            .into()
        )
    );
}

#[test]
fn opt_in_is_independent_of_database_uri_and_scopes_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("csv");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("names.csv"), "name,year\nAda,2026\nLin,2025\n").unwrap();
    let outside = dir.path().join("outside.csv");
    fs::write(&outside, "private\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join("names.csv"), root.join("inside.csv")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("escape.csv")).unwrap();
    }

    for uri in [
        ":memory:".to_owned(),
        dir.path().join("bundle.rl").to_string_lossy().into_owned(),
        dir.path().join("database").to_string_lossy().into_owned(),
    ] {
        let db = Database::open_with(&uri, options(&root, None)).unwrap();
        assert_eq!(csv(&db, "names.csv").unwrap().len(), 3);
        let url = local_file_url(&root.join("names.csv"));
        assert_eq!(csv(&db, &url).unwrap().len(), 3);
        #[cfg(unix)]
        assert_eq!(csv(&db, "inside.csv").unwrap().len(), 3);
        for source in [
            "../outside.csv",
            "names.csv/../names.csv",
            outside.to_str().unwrap(),
            "file://localhost/tmp/outside.csv",
            "file:../outside.csv",
            "file:////dev/zero",
            "file:///etc/passwd",
            "/dev/zero",
            "csv",
            "missing.csv",
        ] {
            assert_unavailable(&db, source);
        }
        // A local root does not enable remote sources: an http URL is told
        // apart from a missing file.
        assert_remote_not_enabled(&db, "http://example.org/test.csv");
        assert_unavailable(&db, &local_file_url(&outside));
        assert_unavailable(&db, &format!("{}/../outside.csv", local_file_url(&root)));
        assert_unavailable(&db, &format!("{}/../csv/names.csv", local_file_url(&root)));
        assert_unavailable(
            &db,
            &format!("file://host/{}", url.strip_prefix("file:///").unwrap()),
        );
        assert_unavailable(
            &db,
            &format!("file:////{}", url.strip_prefix("file:///").unwrap()),
        );
        assert_unavailable(&db, &url.replace("names.csv", "names%2ecsv"));
        #[cfg(windows)]
        for source in [
            format!("file:///{}", root.join("names.csv").display()),
            format!("file://{}", root.join("names.csv").display()),
            url.replace("names.csv", "names.csv:stream"),
            r"file:///\\server\share\names.csv".into(),
            r"file:///\\?\C:\names.csv".into(),
            r"file:///\\.\C:\names.csv".into(),
            r"file://C:\names.csv".into(),
            "file:///C:names.csv".into(),
            "C:names.csv".into(),
            r"\names.csv".into(),
        ] {
            assert_unavailable(&db, &source);
        }
        #[cfg(unix)]
        assert_unavailable(&db, "escape.csv");
    }
}

#[test]
fn rejects_bad_config_and_bounds_actual_bytes() {
    let dir = tempfile::tempdir().unwrap();
    for limit in [Some(0), Some(67_108_865), Some(u64::MAX)] {
        let error = Database::open_with(":memory:", options(dir.path(), limit))
            .err()
            .unwrap();
        assert_eq!(error, Error::semantic("LOAD CSV invalid configuration"));
    }
    let missing = dir.path().join("absent");
    assert_eq!(
        Database::open_with(":memory:", options(&missing, None))
            .err()
            .unwrap(),
        Error::semantic("LOAD CSV invalid configuration")
    );
    let file_root = dir.path().join("not-a-dir");
    fs::write(&file_root, "x").unwrap();
    assert_eq!(
        Database::open_with(":memory:", options(&file_root, None))
            .err()
            .unwrap(),
        Error::semantic("LOAD CSV invalid configuration")
    );
    let db = Database::open_with(":memory:", options(dir.path(), Some(5))).unwrap();
    fs::write(dir.path().join("exact.csv"), b"a,b\nc").unwrap();
    fs::write(dir.path().join("large.csv"), b"a,b\nc\n").unwrap();
    assert_eq!(csv(&db, "exact.csv").unwrap().len(), 2);
    assert_eq!(
        csv(&db, "large.csv").unwrap_err(),
        Error::execution("LOAD CSV file exceeds byte limit")
    );
    fs::write(dir.path().join("invalid.csv"), [0xff]).unwrap();
    assert_unavailable(&db, "invalid.csv");
    // A limit without a root does not grant access.
    let no_root = Database::open_with(
        ":memory:",
        OpenOptions {
            load_csv_max_bytes: Some(5),
            mode: relate::OpenMode::Writable,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    assert_unavailable(&no_root, "exact.csv");

    fs::write(
        dir.path().join("default-too-large.csv"),
        vec![b'x'; 8_388_609],
    )
    .unwrap();
    let default_cap = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    assert_eq!(
        csv(&default_cap, "default-too-large.csv").unwrap_err(),
        Error::execution("LOAD CSV file exceeds byte limit")
    );
}

#[test]
fn invalid_csv_options_do_not_create_persistent_storage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("csv");
    fs::create_dir(&root).unwrap();
    for (name, configured_root, limit) in [
        ("bad-limit", root.clone(), Some(0)),
        ("bad-root.rl", root.join("missing"), None),
        ("bad-ceiling", root.clone(), Some(u64::MAX)),
    ] {
        let uri = dir.path().join(name);
        let error = Database::open_with(uri.to_str().unwrap(), options(&configured_root, limit))
            .err()
            .unwrap();
        assert_eq!(error, Error::semantic("LOAD CSV invalid configuration"));
        assert!(!uri.exists(), "invalid CSV options created {name}");
        assert!(!uri.with_extension("wal").exists());
    }
}

#[cfg(unix)]
#[test]
fn special_files_are_rejected_without_reading() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open_with(":memory:", options(dir.path(), Some(5))).unwrap();
    assert_unavailable(&db, "file:///dev/zero");
    let fifo = dir.path().join("pipe.csv");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    assert_unavailable(&db, "pipe.csv");
}

#[test]
fn repeated_input_rows_and_nested_paths_use_same_capability() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rows.csv"), "a\nb\n").unwrap();
    let db = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    let mut conn = db.connect().unwrap();
    let result = conn
        .query("UNWIND [1,2,3] AS n LOAD CSV FROM 'rows.csv' AS row RETURN n, row")
        .unwrap();
    assert_eq!(result.rows.len(), 6);
    assert_eq!(
        result
            .rows
            .iter()
            .filter(|r| r[1] == Value::List(vec![Value::String("a".into())].into()))
            .count(),
        3
    );

    let nested = "CALL { LOAD CSV FROM 'rows.csv' AS row RETURN row } RETURN row";
    assert_eq!(conn.query(nested).unwrap().rows.len(), 2);
    let next = "LOAD CSV FROM 'rows.csv' AS row RETURN row NEXT LOAD CSV FROM 'rows.csv' AS second RETURN second";
    assert_eq!(conn.query(next).unwrap().rows.len(), 4);
    let write = "LOAD CSV FROM 'rows.csv' AS row CREATE (:Imported {name: row[0]})";
    conn.query(write).unwrap();
    assert_eq!(
        conn.query("MATCH (n:Imported) RETURN count(n)")
            .unwrap()
            .rows[0][0],
        Value::Int(2)
    );
    conn.begin().unwrap();
    assert_eq!(conn.query(nested).unwrap().rows.len(), 2);
    conn.rollback().unwrap();
    let denied = Database::open(":memory:").unwrap();
    for query in [nested, write, next] {
        let error = denied.connect().unwrap().query(query).unwrap_err();
        assert_eq!(
            error,
            Error::execution("LOAD CSV file unavailable"),
            "{query}: {error}"
        );
    }
    for query in [
        "RETURN COUNT { LOAD CSV FROM 'rows.csv' AS row RETURN row } AS n",
        "RETURN COLLECT { LOAD CSV FROM 'rows.csv' AS row RETURN row } AS rows",
        "RETURN EXISTS { LOAD CSV FROM 'rows.csv' AS row RETURN row } AS yes",
    ] {
        let error = db.connect().unwrap().query(query).unwrap_err();
        assert!(matches!(error, Error::Syntax(_)), "{query}: {error}");
    }
}

/// ADR-0669: a terminal `LOAD CSV` projects rows by the canonical
/// trailing-clause table, so the `IN TRANSACTIONS` batch pass must not
/// take it — the per-row path emits the CSV rows per input row (2 × 2),
/// never one pass-through outer row each.
#[test]
fn in_transactions_terminal_load_csv_keeps_per_row_row_count() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rows.csv"), "a\nb\n").unwrap();
    let db = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    let mut conn = db.connect().unwrap();
    let result = conn
        .query(
            "UNWIND [1, 2] AS n \
             CALL (n) { LOAD CSV FROM 'rows.csv' AS row } \
             IN TRANSACTIONS OF 2 ROWS \
             RETURN n",
        )
        .unwrap();
    assert_eq!(
        result.rows.len(),
        4,
        "two input rows x two CSV lines: the per-row path emits the body's \
         projected rows, never one pass-through outer row each"
    );
}

/// A host fetcher with a canned answer that records the URLs it was asked for.
#[derive(Debug)]
struct CannedRemote {
    answer: Result<Vec<u8>, RemoteFailure>,
    urls: Mutex<Vec<String>>,
}

impl CannedRemote {
    fn new(answer: Result<Vec<u8>, RemoteFailure>) -> Arc<Self> {
        Arc::new(Self {
            answer,
            urls: Mutex::new(Vec::new()),
        })
    }

    fn serving(body: &str) -> Arc<Self> {
        Self::new(Ok(body.as_bytes().to_vec()))
    }

    fn urls(&self) -> Vec<String> {
        self.urls.lock().unwrap().clone()
    }
}

impl CsvRemote for CannedRemote {
    fn fetch(&self, url: &str, _max_bytes: u64) -> Result<Vec<u8>, RemoteFailure> {
        self.urls.lock().unwrap().push(url.to_owned());
        self.answer.clone()
    }
}

fn remote_options(remote: &Arc<CannedRemote>) -> OpenOptions {
    OpenOptions {
        load_csv_remote: Some(remote.clone()),
        mode: relate::OpenMode::Writable,
        ..OpenOptions::default()
    }
}

#[test]
fn remote_sources_are_denied_unless_the_host_supplies_a_fetcher() {
    let dir = tempfile::tempdir().unwrap();
    // Neither the default open nor an open with a local root enables them.
    let plain = Database::open(":memory:").unwrap();
    assert_remote_not_enabled(&plain, "https://example.org/people.csv");
    assert_remote_not_enabled(&plain, "http://example.org/people.csv");
    let rooted = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    assert_remote_not_enabled(&rooted, "https://example.org/people.csv");
}

#[test]
fn a_host_fetcher_serves_http_sources_through_a_query() {
    let remote = CannedRemote::serving("name,age\nAda,36\nLin,41\n");
    let db = Database::open_with(":memory:", remote_options(&remote)).unwrap();
    let mut conn = db.connect().unwrap();

    // The same URL twice in one statement is one request, and the fragment
    // never reaches the host.
    let result = conn
        .query(
            "UNWIND [1, 2] AS i \
             LOAD CSV WITH HEADERS FROM 'https://example.org/people.csv?sig=1#top' AS row \
             RETURN i, row.name AS name ORDER BY i, name",
        )
        .unwrap();
    assert_eq!(result.rows.len(), 4);
    assert_eq!(result.rows[0][1], Value::String("Ada".into()));
    assert_eq!(
        remote.urls(),
        vec!["https://example.org/people.csv?sig=1".to_owned()]
    );

    // A later statement is a new snapshot: it asks the host again.
    conn.query("LOAD CSV FROM 'https://example.org/people.csv?sig=1' AS row RETURN count(*)")
        .unwrap();
    assert_eq!(remote.urls().len(), 2);
}

#[test]
fn host_failures_surface_as_generic_typed_errors() {
    for (failure, message) in [
        (
            RemoteFailure::Status(404),
            "LOAD CSV remote source returned HTTP 404",
        ),
        (RemoteFailure::Timeout, "LOAD CSV remote source timed out"),
        (RemoteFailure::Redirect, "LOAD CSV remote redirect refused"),
        (
            RemoteFailure::Unreachable,
            "LOAD CSV remote source unreachable",
        ),
        (
            RemoteFailure::ExceededLimit,
            "LOAD CSV file exceeds byte limit",
        ),
    ] {
        let remote = CannedRemote::new(Err(failure));
        let db = Database::open_with(":memory:", remote_options(&remote)).unwrap();
        let error = csv(&db, "https://private-host.example/secret/people.csv").unwrap_err();
        assert_eq!(error, Error::execution(message));
        assert!(!error.to_string().contains("private-host"), "{error}");
    }
}

#[test]
fn a_remote_fetcher_enables_neither_local_files_nor_credentials_in_urls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.csv");
    fs::write(&path, "secret\n").unwrap();
    let remote = CannedRemote::serving("x\n");
    let db = Database::open_with(":memory:", remote_options(&remote)).unwrap();

    assert_unavailable(&db, path.to_str().unwrap());
    assert_unavailable(&db, &local_file_url(&path));
    let error = csv(&db, "https://user:hunter2@example.org/people.csv").unwrap_err();
    assert_eq!(
        error,
        Error::execution("LOAD CSV remote URL must not carry credentials")
    );
    assert!(!error.to_string().contains("hunter2"));
    assert!(remote.urls().is_empty());
}

#[test]
fn a_local_root_and_a_remote_fetcher_work_side_by_side() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rows.csv"), "local\n").unwrap();
    let remote = CannedRemote::serving("remote\n");
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            load_csv_dir: Some(dir.path().to_path_buf()),
            load_csv_remote: Some(remote.clone()),
            mode: relate::OpenMode::Writable,
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let local = csv(&db, "rows.csv").unwrap();
    let remote_rows = csv(&db, "https://example.org/rows.csv").unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(remote_rows.len(), 1);
    assert_eq!(remote.urls().len(), 1);
}

#[test]
fn linenumber_and_file_describe_the_row_the_clause_is_reading() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("people.csv"), "name\nAda\nLin\n").unwrap();
    let db = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    let mut conn = db.connect().unwrap();
    // WITH HEADERS: the header is line 1, the first data row is line 2.
    let headed = conn
        .query(
            "LOAD CSV WITH HEADERS FROM 'people.csv' AS row \
             RETURN row.name AS name, linenumber() AS line, file() AS file",
        )
        .unwrap();
    let file = Value::String("people.csv".into());
    assert_eq!(
        headed.rows,
        vec![
            vec![Value::String("Ada".into()), Value::Int(2), file.clone()],
            vec![Value::String("Lin".into()), Value::Int(3), file.clone()],
        ]
    );
    // Without headers every record is data: the first row is line 1.
    let plain = conn
        .query("LOAD CSV FROM 'people.csv' AS row RETURN linenumber()")
        .unwrap();
    assert_eq!(
        plain.rows,
        vec![
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ]
    );
    // `file()` is the spelling the query used: no host directory leaks.
    let url = local_file_url(&dir.path().join("people.csv"));
    let by_url = conn
        .query_with_params(
            "LOAD CSV FROM $src AS row RETURN file() LIMIT 1",
            BTreeMap::from([("src".into(), Value::String(url.clone().into()))]),
        )
        .unwrap();
    assert_eq!(by_url.rows, vec![vec![Value::String(url.into())]]);
    // Outside `LOAD CSV` both are null.
    let outside = conn.query("RETURN linenumber(), file()").unwrap();
    assert_eq!(outside.rows, vec![vec![Value::Null, Value::Null]]);
}

#[test]
fn a_load_csv_row_variable_is_visible_in_a_scoped_call_body() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.csv");
    fs::write(&path, "a\nb\n").unwrap();
    let db = Database::open_with(":memory:", options(dir.path(), None)).unwrap();
    let mut conn = db.connect().unwrap();
    let params = BTreeMap::from([("src".into(), Value::String(local_file_url(&path).into()))]);
    // The row variable of a LOAD CSV inside `CALL () { }` / `CALL (*) { }` /
    // `CALL (x) { }` is a body binding, as it is inside a bare `CALL { }`.
    for scope in ["()", "(*)", "", "(q)"] {
        let query = format!(
            "WITH 1 AS q CALL {scope} {{ LOAD CSV FROM $src AS row RETURN row[0] AS first }} \
             RETURN first ORDER BY first"
        );
        let rows = conn
            .query_with_params(&query, params.clone())
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .rows;
        assert_eq!(
            rows,
            vec![
                vec![Value::String("a".into())],
                vec![Value::String("b".into())]
            ],
            "{query}"
        );
    }
    // An undefined name in the body is still rejected.
    let err = conn
        .query_with_params(
            "CALL () { LOAD CSV FROM $src AS row RETURN missing AS first } RETURN first",
            params,
        )
        .unwrap_err();
    assert!(err.to_string().contains("missing"), "{err}");
}
