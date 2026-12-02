//! ADR-0734's store-on end-to-end parity: a parquet-wide restore reopened
//! with the vortex-store opt-in answers every step of a write / commit /
//! abort / older-timestamp / WAL-replay lane exactly as the store-off open,
//! and a seeded randomized predicate lane agrees on 500+ generated filters
//! over Int, Float (NaN included) and Utf8 keys.
//!
//! A file of its own, not the shared integration binary: the store-off
//! oracle is a second open in the same process, and `RELATE_PREVIEW` is read
//! once per open — a sibling test setting it store-on would silently make
//! both sides store-on (the preview-Once rule in
//! `docs/testing/test-binaries.md`).

#![cfg(feature = "vortex-store")]

use relate::{Connection, Database, OpenOptions};
use relate_test_support::rng::Rng;

fn store_on() -> OpenOptions {
    OpenOptions {
        vortex_store: true,
        ..Default::default()
    }
}

/// One result's cells rendered through their Display form. NaN renders
/// `NaN`, so the comparison is exact where `Value`'s own `PartialEq` is not
/// (NaN != NaN).
fn rows(conn: &mut Connection, cypher: &str) -> Vec<Vec<String>> {
    conn.query(cypher)
        .unwrap_or_else(|error| panic!("query failed: {cypher}: {error}"))
        .rows
        .into_iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

/// The three probe shapes a store tier can change: a WHERE filter, a full
/// RETURN projection, and the aggregate folds.
const PROBES: [(&str, &str); 3] = [
    (
        "where",
        "MATCH (n:N) WHERE n.i >= 20 AND n.s <> 'skip' RETURN id(n) AS id ORDER BY id(n)",
    ),
    (
        "return",
        "MATCH (n:N) RETURN id(n) AS id, n.i AS i, n.f AS f, n.s AS s ORDER BY id(n)",
    ),
    (
        "aggregates",
        "MATCH (n:N) RETURN count(n) AS n, count(n.i) AS ci, sum(n.i) AS si, \
         min(n.i) AS lo, max(n.i) AS hi",
    ),
];

/// One probe's name and its rendered rows.
type Probe = (&'static str, Vec<Vec<String>>);

/// One step's name and the three probes taken there.
type Step = (&'static str, Vec<Probe>);

fn probe(conn: &mut Connection) -> Vec<Probe> {
    PROBES
        .iter()
        .map(|(name, cypher)| (*name, rows(conn, cypher)))
        .collect()
}

/// One lane's captured steps plus the column-source part counts that make
/// the store tier visible to the assertions.
struct Lane {
    steps: Vec<Step>,
    parts_on_reopen: usize,
    parts_on_replay: usize,
}

const SEED: &str = "CREATE (:N {i: 10, f: 1.5, s: 'alpha'}), \
                           (:N {i: 20, f: 2.5, s: 'beta'}), \
                           (:N {i: 30, f: 3.5, s: 'gamma'}), \
                           (:N {i: 40, f: 4.5, s: 'skip'}), \
                           (:N {i: 50, f: 5.5, s: 'alpha'}), \
                           (:N {i: 60, f: 6.5, s: 'delta'})";

/// The whole lane over one fresh store: seed, checkpoint, reopen with
/// `options`, write/commit, abort, read at an older timestamp, checkpoint,
/// a WAL-only write, reopen, replay.
fn lane(options: OpenOptions) -> Lane {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();

    // The checkpoint's parquet-wide node part is what every later open
    // restores from.
    {
        let db = Database::open_with(&uri, options.clone()).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query(SEED).unwrap();
        db.checkpoint().unwrap();
    }

    let db = Database::open_with(&uri, options.clone()).unwrap();
    let parts_on_reopen = db.column_source_parts();
    let mut conn = db.connect().unwrap();
    let mut steps = vec![("reopen", probe(&mut conn))];

    // Commit: a create, a property update and a delete.
    conn.query("CREATE (:N {i: 80, f: 8.5, s: 'eps'})").unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31, n.s = 'changed'")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 40 DETACH DELETE n")
        .unwrap();
    let committed = probe(&mut conn);
    steps.push(("committed", committed.clone()));

    // Abort: the explicit transaction's writes roll back, so every probe
    // answers the committed state.
    conn.begin().unwrap();
    conn.query("CREATE (:N {i: 999, f: 9.5, s: 'ghost'})")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 10 SET n.i = -10")
        .unwrap();
    conn.rollback().unwrap();
    let aborted = probe(&mut conn);
    assert_eq!(
        aborted, committed,
        "an aborted write leaves every probe at the committed state"
    );
    steps.push(("aborted", aborted));

    // Older timestamp: the reader pins a snapshot, another connection
    // commits newer values, and the pinned reads must still answer the
    // pinned state.
    let mut pinned = db.connect().unwrap();
    pinned.begin().unwrap();
    let pinned_before = probe(&mut pinned);
    assert_eq!(
        pinned_before, committed,
        "the pinned transaction starts at the committed state"
    );
    conn.query("MATCH (n:N) WHERE n.i = 50 SET n.i = 500")
        .unwrap();
    conn.query("CREATE (:N {i: 90, f: 9.0, s: 'zeta'})")
        .unwrap();
    let pinned_after = probe(&mut pinned);
    assert_eq!(
        pinned_after, pinned_before,
        "a pinned read cannot see a newer commit"
    );
    pinned.rollback().unwrap();
    drop(pinned);
    steps.push(("pinned_old_ts", pinned_after));
    let current = probe(&mut conn);
    assert_ne!(
        current, committed,
        "the newer commit is visible to a fresh read"
    );
    steps.push(("after_newer_commit", current));

    // WAL replay: checkpoint the committed state, write above the
    // checkpoint floor, reopen and replay.
    db.checkpoint().unwrap();
    conn.query("CREATE (:N {i: 95, f: 9.5, s: 'wal'})").unwrap();
    drop(conn);
    drop(db);

    let db = Database::open_with(&uri, options).unwrap();
    let parts_on_replay = db.column_source_parts();
    let mut conn = db.connect().unwrap();
    let replayed = probe(&mut conn);
    assert_eq!(
        rows(&mut conn, "MATCH (n:N) WHERE n.i = 95 RETURN count(n) AS c"),
        vec![vec!["1".to_string()]],
        "the WAL-only row replays on reopen"
    );
    steps.push(("replayed", replayed));

    Lane {
        steps,
        parts_on_reopen,
        parts_on_replay,
    }
}

/// A store-on reopen answers the write, commit, abort, older-timestamp and
/// WAL-replay lane exactly as the store-off reopen, at every step.
#[test]
fn store_on_parity_lifecycle_matches_store_off() {
    let off = lane(OpenOptions::default());
    let on = lane(store_on());

    assert_eq!(
        off.parts_on_reopen, 0,
        "the store-off open attaches no source"
    );
    assert_eq!(
        off.parts_on_replay, 0,
        "the store-off reopen attaches no source"
    );
    assert!(
        on.parts_on_reopen >= 1,
        "the store-on open restores the parquet-wide part"
    );
    assert!(
        on.parts_on_replay >= 1,
        "the store-on reopen restores the checkpointed part"
    );

    for ((step, on_steps), (_, off_steps)) in on.steps.iter().zip(&off.steps) {
        assert_eq!(
            on_steps, off_steps,
            "step `{step}` answers differently with the store on"
        );
    }
    assert_eq!(on.steps.len(), off.steps.len());
}

/// What the generated predicate set covered, so the fuzz cannot drift into
/// one shape and still pass.
#[derive(Default)]
struct Coverage {
    comparisons: usize,
    in_list: usize,
    is_null: usize,
    and: usize,
    or: usize,
    not: usize,
    int_key: usize,
    float_key: usize,
    utf8_key: usize,
    nan_literal: usize,
}

const COMPARISONS: [&str; 6] = ["<", "<=", ">", ">=", "=", "<>"];

fn leaf(rng: &mut Rng, coverage: &mut Coverage) -> String {
    match rng.below(5) {
        0 => {
            coverage.comparisons += 1;
            coverage.int_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&["-5", "0", "3", "7", "12", "31", "null"]);
            format!("n.i {op} {literal}")
        }
        1 => {
            coverage.comparisons += 1;
            coverage.float_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&[
                "-2.5", "0.0", "1.0", "3.5", "8.5", "nan", "inf", "-inf", "null",
            ]);
            if literal == "nan" {
                coverage.nan_literal += 1;
            }
            format!("n.f {op} {literal}")
        }
        2 => {
            coverage.comparisons += 1;
            coverage.utf8_key += 1;
            let op = rng.pick(&COMPARISONS);
            let literal = rng.pick(&["'alpha'", "'beta'", "'gamma'", "'skip'", "'zzz'", "null"]);
            format!("n.s {op} {literal}")
        }
        3 => {
            coverage.in_list += 1;
            match rng.below(3) {
                0 => {
                    coverage.int_key += 1;
                    format!(
                        "n.i IN [{}]",
                        rng.pick(&["-5, 0, 7", "3, 31, 60", "12, 90"])
                    )
                }
                1 => {
                    coverage.float_key += 1;
                    if rng.next_u64().is_multiple_of(2) {
                        coverage.nan_literal += 1;
                        format!("n.f IN [{}, nan]", rng.pick(&["0.0", "1.0, 8.5", "-2.5"]))
                    } else {
                        format!("n.f IN [{}, inf]", rng.pick(&["0.0", "3.5, 9.0"]))
                    }
                }
                _ => {
                    coverage.utf8_key += 1;
                    format!(
                        "n.s IN [{}]",
                        rng.pick(&["'alpha', 'beta'", "'gamma', 'skip'", "'wal', 'zeta'"])
                    )
                }
            }
        }
        _ => {
            coverage.is_null += 1;
            let key = rng.pick(&["i", "f", "s"]);
            match key {
                "i" => coverage.int_key += 1,
                "f" => coverage.float_key += 1,
                _ => coverage.utf8_key += 1,
            }
            if rng.next_u64().is_multiple_of(2) {
                format!("n.{key} IS NULL")
            } else {
                format!("NOT (n.{key} IS NULL)")
            }
        }
    }
}

fn predicate(rng: &mut Rng, coverage: &mut Coverage) -> String {
    match rng.below(3) {
        0 => {
            coverage.not += 1;
            format!("NOT ({})", leaf(rng, coverage))
        }
        1 => {
            coverage.and += 1;
            format!("({}) AND ({})", leaf(rng, coverage), leaf(rng, coverage))
        }
        _ => {
            coverage.or += 1;
            format!("({}) OR ({})", leaf(rng, coverage), leaf(rng, coverage))
        }
    }
}

/// Build one store's fuzz graph: Int, Float (NaN and infinities included)
/// and Utf8 keys, with the key absent on some nodes so IS NULL has both
/// answers.
const FUZZ_SEED: &str = "CREATE (:F {i: 0, f: 0.5, s: 'alpha'}), \
                                (:F {i: -5, f: nan, s: 'beta'}), \
                                (:F {i: 3, f: inf, s: 'gamma'}), \
                                (:F {i: 7, f: -2.5, s: 'skip'}), \
                                (:F {i: 12, f: 3.5, s: 'delta'}), \
                                (:F {i: 31, f: 8.5, s: 'alpha'}), \
                                (:F {f: 1.0, s: 'beta'}), \
                                (:F {i: 60, s: 'epsilon'}), \
                                (:F {i: -11, f: -inf}), \
                                (:F {f: nan}), \
                                (:F {i: 3, f: 0.0, s: 'alpha'}), \
                                (:F {i: 7, f: 3.5, s: 'gamma'}), \
                                (:F {i: 90, f: 9.0, s: 'wal'}), \
                                (:F {s: 'skip'}), \
                                (:F {i: 12, f: -2.5, s: 'beta'}), \
                                (:F {i: -5, f: 8.5, s: 'delta'})";

/// A store opened with `options` after seeding and checkpointing FUZZ_SEED.
fn fuzz_store(options: OpenOptions) -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open_with(&uri, options.clone()).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query(FUZZ_SEED).unwrap();
        db.checkpoint().unwrap();
    }
    let db = Database::open_with(&uri, options).unwrap();
    (dir, db)
}

/// 600 seeded predicates over Int, Float (NaN included) and Utf8 keys,
/// generated from comparisons, IN, IS NULL, AND, OR and NOT, answer
/// identically store-on and store-off.
#[test]
fn store_on_fuzz_predicates_match_store_off() {
    let (_off_dir, off) = fuzz_store(OpenOptions::default());
    let (_on_dir, on) = fuzz_store(store_on());
    assert_eq!(
        off.column_source_parts(),
        0,
        "the store-off oracle has no source"
    );
    assert!(
        on.column_source_parts() >= 1,
        "the store-on side restores the parquet-wide part"
    );

    let mut off_conn = off.connect().unwrap();
    let mut on_conn = on.connect().unwrap();
    let mut rng = Rng(0x5EED_CAFE_F00D_1234);
    let mut coverage = Coverage::default();

    const PREDICATES: usize = 600;
    for _ in 0..PREDICATES {
        let pred = predicate(&mut rng, &mut coverage);
        let statement = format!("MATCH (n:F) WHERE {pred} RETURN id(n) AS id ORDER BY id(n)");
        assert_eq!(
            rows(&mut on_conn, &statement),
            rows(&mut off_conn, &statement),
            "predicate `{pred}` diverged"
        );
    }

    let covered = coverage.comparisons
        + coverage.in_list
        + coverage.is_null
        + coverage.and
        + coverage.or
        + coverage.not;
    assert!(
        covered >= 500,
        "the fuzz ran {PREDICATES} predicates with {covered} covered forms"
    );
    assert!(
        coverage.comparisons > 0
            && coverage.in_list > 0
            && coverage.is_null > 0
            && coverage.and > 0
            && coverage.or > 0
            && coverage.not > 0,
        "every predicate form must appear: comparisons {}, IN {}, IS NULL {}, AND {}, OR {}, NOT {}",
        coverage.comparisons,
        coverage.in_list,
        coverage.is_null,
        coverage.and,
        coverage.or,
        coverage.not
    );
    assert!(
        coverage.int_key > 0 && coverage.float_key > 0 && coverage.utf8_key > 0,
        "every key type must appear: Int {}, Float {}, Utf8 {}",
        coverage.int_key,
        coverage.float_key,
        coverage.utf8_key
    );
    assert!(coverage.nan_literal > 0, "a NaN literal must be exercised");
}

// ---- The seal step (ADR-0734 point 6) ----------------------------------

/// A store opened store-on after seeding `SEED` and checkpointing it.
fn sealed_store(uri: &str) -> Database {
    {
        let db = Database::open_with(uri, store_on()).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query(SEED).unwrap();
        db.checkpoint().unwrap();
    }
    Database::open_with(uri, store_on()).unwrap()
}

/// The checkpoint's seal folds the writes into the base chunks and drops the
/// delta: after the checkpoint the delta is empty, and a reopen reads the
/// written values back from the base tier the checkpoint published.
#[test]
fn delta_seal_checkpoint_reopen_reads_the_written_values_from_the_base_tier() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = sealed_store(&uri);
    assert!(
        db.column_source_parts() >= 1,
        "the store-on open restored a part"
    );
    let mut conn = db.connect().unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31, n.s = 'changed'")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 40 DETACH DELETE n")
        .unwrap();
    conn.query("CREATE (:N {i: 80, f: 8.5, s: 'created'})")
        .unwrap();
    assert!(
        db.column_source_delta_rows() > 0,
        "the writes are the delta before the checkpoint"
    );

    db.checkpoint().unwrap();
    assert_eq!(
        db.column_source_delta_rows(),
        0,
        "the checkpoint's seal folded every committed delta row"
    );

    let read = "MATCH (n:N) RETURN id(n) AS id, n.i AS i, n.s AS s ORDER BY id(n)";
    let expected = rows(&mut conn, read);
    assert_eq!(
        rows(
            &mut conn,
            "MATCH (n:N) WHERE n.i = 31 AND n.s = 'changed' RETURN count(n) AS c"
        ),
        vec![vec!["1".to_string()]],
        "the written row is the committed state"
    );
    drop(conn);
    drop(db);

    let db = Database::open_with(&uri, store_on()).unwrap();
    assert_eq!(
        db.column_source_delta_rows(),
        0,
        "a reopen starts with an empty delta"
    );
    let mut conn = db.connect().unwrap();
    assert_eq!(
        rows(&mut conn, read),
        expected,
        "the reopen reads the written values from the checkpoint's base tier"
    );
}

/// A WAL-only write above a sealed checkpoint still replays on reopen: the
/// seal's in-memory rewrite leaves the WAL tail untouched.
#[test]
fn delta_seal_wal_replay_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = sealed_store(&uri);
    let mut conn = db.connect().unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31")
        .unwrap();
    db.checkpoint().unwrap();
    assert_eq!(
        db.column_source_delta_rows(),
        0,
        "the seal folded the write"
    );
    // Above the checkpoint floor: the WAL is the only home of this row.
    conn.query("CREATE (:N {i: 95, f: 9.5, s: 'wal'})").unwrap();
    drop(conn);
    drop(db);

    let db = Database::open_with(&uri, store_on()).unwrap();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        rows(&mut conn, "MATCH (n:N) WHERE n.i = 31 RETURN count(n) AS c"),
        vec![vec!["1".to_string()]],
        "the sealed write is in the checkpoint"
    );
    assert_eq!(
        rows(&mut conn, "MATCH (n:N) WHERE n.i = 95 RETURN count(n) AS c"),
        vec![vec!["1".to_string()]],
        "the WAL-only row replays on reopen"
    );
}

/// A fault injected during the seal leaves the published checkpoint intact:
/// the seal runs after the dump, so a reopen answers the new files, never a
/// mix of the old and the new state.
#[test]
fn delta_seal_crash_during_the_seal_reopens_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    let db = sealed_store(&uri);
    let mut conn = db.connect().unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 30 SET n.i = 31, n.s = 'changed'")
        .unwrap();
    conn.query("MATCH (n:N) WHERE n.i = 50 SET n.i = 51, n.s = 'changed'")
        .unwrap();
    let read = "MATCH (n:N) RETURN n.i AS i, n.s AS s ORDER BY n.i";
    let written = rows(&mut conn, read);
    assert_eq!(written.len(), 6, "every row is still live before the dump");

    // The checkpoint publishes, then the seal refuses before folding any
    // part: the failed seal is reported, the checkpoint stays durable.
    relate_executor::with_seal_fault_after(0, || db.checkpoint()).unwrap();
    assert!(
        db.column_source_delta_rows() > 0,
        "the injected fault stopped the seal before it folded a row"
    );
    drop(conn);
    drop(db);

    let db = Database::open_with(&uri, store_on()).unwrap();
    let mut conn = db.connect().unwrap();
    // The reopen answers the published checkpoint — the whole written state,
    // never a row mixing the old and the new values.
    assert_eq!(
        rows(&mut conn, read),
        written,
        "the reopen answers the published checkpoint, never a mix"
    );
}
