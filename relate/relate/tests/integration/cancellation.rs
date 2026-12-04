//! Cooperative query cancellation (ADR-0111).
//!
//! A query running long enough to be cancelled from another thread returns the
//! typed [`Error::Cancelled`] (displayed as `query cancelled`), and the
//! connection it ran on stays usable.

use std::collections::BTreeMap;
use std::time::Duration;

use relate::{CancelToken, CapacityKind, Connection, Database, Error, OpenOptions, Value};

/// Calibration for the in-loop cancellation tests below.
///
/// Each of those tests first runs its query *un-cancelled* to prove the
/// workload outlasts the 20 ms cancel latency, so the cancelled run must
/// have been stopped inside the loop under test and not at a clause
/// boundary. A fixed workload size cannot guarantee that across compilation
/// profiles: what takes hundreds of milliseconds in the dev profile
/// finishes in tens of milliseconds under an optimized engine (an
/// opt-level-raised `[profile.test]`, corpus, release — see the profile
/// matrix in docs/testing/runtime.md). So the tests escalate the workload
/// until the un-cancelled control reaches `CALIBRATION_TARGET`, and only
/// ever assert the looser `CALIBRATION_FLOOR`.
const CALIBRATION_FLOOR: Duration = Duration::from_millis(80);
const CALIBRATION_TARGET: Duration = Duration::from_millis(200);

/// Why a calibration ladder stopped escalating.
#[derive(PartialEq, Eq)]
enum LadderStop {
    /// A rung reached `CALIBRATION_TARGET`.
    Target,
    /// The ladder ran out of rungs, none reaching the target.
    Exhausted,
    /// The next rung's setup was refused by a store limit: a
    /// single-statement CREATE whose commit record would cross the WAL
    /// payload cap (ADR-0086) cannot be committed, on any host and at any
    /// compilation profile — the refusal is size-determined, not
    /// speed-determined. Every larger rung would be refused the same way,
    /// so the last rung that fits is the largest workload this host can
    /// build, and the test asserts on it.
    StoreLimit,
}

/// A setup statement refused because its one commit record would cross the
/// WAL payload cap (ADR-0086; `Error::WAL_PAYLOAD_CAP_BYTES` in
/// relate-core). The refusal is the capacity family's
/// `CapacityKind::WalPayload` kind (ADR-0494): the public API
/// discriminates it by variant and kind, not by parsing the rendered
/// message, and nothing else in the engine raises it (the WAL scanner's
/// over-cap length diagnostic stays `Error::Storage`).
fn refused_for_wal_payload_cap(err: &Error) -> bool {
    matches!(
        err,
        Error::Capacity {
            kind: CapacityKind::WalPayload,
            ..
        }
    )
}

/// Run one calibration rung's setup statement. `None` means the rung does
/// not fit this host: the statement's one commit record is over the WAL
/// payload cap, and — the refusal being size-determined — no larger rung
/// of a single-statement ladder will fit either, so the caller stops
/// escalating. Any other setup failure is a real bug and panics, with
/// `what` naming the rung.
fn rung_setup(conn: &mut Connection, stmt: &str, what: &str) -> Option<()> {
    match conn.query(stmt) {
        Ok(_) => Some(()),
        Err(err) if refused_for_wal_payload_cap(&err) => None,
        Err(err) => panic!("{what} failed: {err}"),
    }
}

/// Run `attempt` at each ladder size until one reaches
/// `CALIBRATION_TARGET`, returning that run's payload, its duration, and
/// why the ladder stopped.
///
/// `attempt` returns `None` when the rung cannot be built on this host at
/// all — its setup was refused for a store limit
/// ([`refused_for_wal_payload_cap`]). The ladder then stops escalating
/// ([`LadderStop::StoreLimit`]) and returns the last *built* rung's result.
///
/// If no run reaches the target (a fast profile, the ladder's cap, or the
/// store limit), the last built run's result is returned — the tests then
/// fail their `CALIBRATION_FLOOR` assertion (see
/// [`assert_uncancelled_outlasts_floor`]), so the workload is never
/// silently too small to discriminate.
fn calibrate<R>(
    ladder: impl Iterator<Item = i64>,
    mut attempt: impl FnMut(i64) -> Option<(R, Duration)>,
) -> (R, Duration, LadderStop) {
    let mut last = None;
    for size in ladder {
        let Some(run) = attempt(size) else {
            let (payload, duration) =
                last.expect("the first calibration rung was refused by a store limit");
            return (payload, duration, LadderStop::StoreLimit);
        };
        if run.1 >= CALIBRATION_TARGET {
            return (run.0, run.1, LadderStop::Target);
        }
        last = Some(run);
    }
    let (payload, duration) = last.expect("calibration ladder must not be empty");
    (payload, duration, LadderStop::Exhausted)
}

/// The un-cancelled control must outlast `CALIBRATION_FLOOR`, or the test
/// below cannot discriminate an in-loop cancellation check from a
/// clause-boundary one. When the ladder was stopped by the store's WAL
/// payload cap, the failure diagnostic names that constraint: this host
/// cannot build a larger single-statement workload, so a control under the
/// floor is an environmental dead end to surface loudly, never a silent
/// pass on a too-small rung.
fn assert_uncancelled_outlasts_floor(elapsed: Duration, stop: LadderStop, workload: &str) {
    let note = if stop == LadderStop::StoreLimit {
        " (escalation stopped at the largest rung the WAL payload cap, ADR-0086, \
         admits — no larger single-statement workload fits)"
    } else {
        ""
    };
    assert!(
        elapsed > CALIBRATION_FLOOR,
        "un-cancelled {workload} finished in {elapsed:?}; too fast to prove that \
         the loop observes cancellation{note}"
    );
}

/// The typed pin: a cancelled run fails with the dedicated
/// [`Error::Cancelled`] variant, not an `Execution` error whose text happens
/// to read "query cancelled" (the Display text is a rendering of the
/// variant, never the contract).
fn assert_cancelled(error: &Error, workload: &str) {
    assert!(
        matches!(error, Error::Cancelled),
        "expected Error::Cancelled from the {workload}, got {error:?}"
    );
}

/// Run `query` on `conn` on a worker thread, cancel it 20 ms in, and return
/// the run's outcome with the wall-clock time from start to join. The one
/// harness every in-loop cancellation test shares; each test keeps its own
/// bound on the returned duration.
fn run_cancelled(
    conn: &mut Connection,
    query: &str,
) -> (relate::Result<relate::QueryResult>, Duration) {
    let token = CancelToken::new();
    let canceller = token.clone();
    let started = std::time::Instant::now();
    let outcome = std::thread::scope(|scope| {
        let running =
            scope.spawn(|| conn.query_with_params_cancellable(query, BTreeMap::new(), canceller));
        std::thread::sleep(Duration::from_millis(20));
        token.cancel();
        running.join().unwrap()
    });
    (outcome, started.elapsed())
}

/// Run `query` on `conn`, cancel it 20 ms in, and assert the cancellation
/// is observed *inside* the workload's loop: the run fails with the
/// cancellation error, returns well before half of `uncancelled_elapsed`
/// (the same query's un-cancelled control), and leaves the connection
/// usable.
///
/// The comparative bound is what makes this discriminating: a
/// clause-boundary check alone only fires *after* the workload's loop
/// returns, so without in-loop checks the cancelled run would take about
/// as long as `uncancelled_elapsed`. Requiring less than half of it
/// leaves generous room for scheduling noise while still failing if the
/// in-loop checks regress; the best of up to five attempts is judged, so one
/// starved run on a loaded host cannot fail it. `workload` names the loop under test;
/// `diagnosis` names the regression a bound failure means for it.
fn assert_cancels_promptly(
    conn: &mut Connection,
    query: &str,
    uncancelled_elapsed: Duration,
    workload: &str,
    diagnosis: &str,
) {
    // A cancelled run's wall clock includes the scheduler's latency for two
    // threads (the worker and the canceller's sleep), which a loaded runner
    // can stretch by well over 100 ms once. A real regression (no in-loop
    // check) makes *every* attempt take about the un-cancelled time, so the
    // best of a few attempts keeps the assertion's meaning while shedding
    // one-off starvation; each attempt must still fail with the cancellation
    // error.
    const ATTEMPTS: usize = 5;
    let bound = uncancelled_elapsed / 2;
    let mut attempts = Vec::with_capacity(ATTEMPTS);
    for _ in 0..ATTEMPTS {
        let (outcome, elapsed) = run_cancelled(conn, query);
        let error = outcome.unwrap_err();
        assert_cancelled(&error, workload);
        attempts.push(elapsed);
        if elapsed < bound {
            break;
        }
    }
    let elapsed = *attempts.iter().min().expect("at least one attempt ran");
    assert!(
        elapsed < bound,
        "cancelled {workload} took {elapsed:?} at best over {attempts:?}, not clearly \
         faster than the {uncancelled_elapsed:?} un-cancelled run (bound {bound:?}); \
         {diagnosis}"
    );

    // The connection stays usable after the cancelled workload.
    let result = conn.query("RETURN 1 AS one").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
}

#[test]
fn cancelling_a_running_query_errors_and_connection_stays_usable() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    let (outcome, _) = run_cancelled(
        &mut conn,
        "UNWIND range(1, 100000) AS a UNWIND range(1, 100000) AS b RETURN a + b",
    );

    let error = outcome.unwrap_err();
    assert_cancelled(&error, "the running query");

    // The same connection still answers a normal query after the cancelled one.
    let result = conn.query("RETURN 1 AS one").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
}

#[test]
fn an_uncancelled_token_runs_the_query_to_completion() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    let result = conn
        .query_with_params_cancellable(
            "UNWIND range(1, 5) AS x RETURN sum(x) AS total",
            BTreeMap::new(),
            CancelToken::new(),
        )
        .unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(15)]]);
}

/// Cancellation must be observed *inside* the `MATCH` scan and relationship
/// expansion, not only at clause boundaries (ADR-0111). This query's dominant
/// cost is the nested `MATCH (a:N),(b:N)` scan: the WHERE residual rejects
/// every pair, so essentially no rows are produced and all the work happens in
/// the candidate loops. Without a check in those loops the clause cannot be
/// stopped until it returns.
#[test]
fn cancelling_inside_a_match_scan_errors_promptly() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    // A few thousand nodes make the pair scan take far longer than the
    // cancellation budget below while keeping setup and memory modest.
    conn.query("UNWIND range(1, 4000) AS i CREATE (:N {v: i})")
        .unwrap();

    let (outcome, elapsed) = run_cancelled(
        &mut conn,
        "MATCH (a:N),(b:N) WHERE a.v + b.v < 0 RETURN count(a) AS n",
    );

    let error = outcome.unwrap_err();
    assert_cancelled(&error, "MATCH scan");
    // The scan observes cancellation through its sampled per-candidate check,
    // so it returns within a few samples of the cancel, not after the whole
    // O(n^2) scan.
    assert!(
        elapsed < Duration::from_secs(2),
        "cancelled MATCH scan took {elapsed:?}, far longer than the cancel latency"
    );

    // The connection stays usable after the cancelled scan.
    let result = conn.query("RETURN 1 AS one").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
}

/// Cancellation must be observed *inside* the one-hop pushdown aggregation
/// fold (ADR-0036/ADR-0111), not only at clause boundaries. This query's
/// dominant cost is the folded `count(b)`: the plan walks every `:N` start
/// node and its single `:R` relationship without materializing a row per edge,
/// so without a sampled check in that loop the clause cannot be stopped until
/// the whole fold returns.
#[test]
fn cancelling_inside_a_one_hop_pushdown_aggregation_errors_promptly() {
    // Each iteration creates its own pair of `:N` nodes joined by one `:R`, so
    // the graph has `n` relationships and roughly `2n` candidate start nodes.
    // The fold dominates query time while keeping setup and memory modest.
    // `n` escalates until the un-cancelled fold provably outlasts the cancel
    // latency at this compilation profile (see the calibration note above),
    // or until the ladder's top rung (3.2M rels). The graph is built in
    // chunks, so the single-statement WAL payload cap does not bound the
    // ladder on a fast host.
    // LABS-851: the bare `MATCH (a)-[:R]->(b) RETURN count(b)` now answers
    // from the rel-type statistics in O(1) — no fold left to cancel. The
    // trivially-true `WHERE b.v >= 0` declines the count short-circuit
    // (a predicate-bearing MATCH is not a count-only shape) while the
    // fold still evaluates it per hop, so the workload this test exists
    // to cancel keeps its shape.
    let query = "MATCH (a)-[:R]->(b) WHERE b.v >= 0 RETURN count(b) AS n";
    let ladder =
        std::iter::successors(Some(50_000_i64), |&n| Some(n * 4)).take_while(|&n| n <= 3_200_000);
    let ((_db, mut conn), uncancelled_elapsed, stop) = calibrate(ladder, |n| {
        let db = Database::open(":memory:").unwrap();
        let mut conn = db.connect().unwrap();
        // One statement per chunk, as the constraint-recheck test does: a
        // 50k-pair chunk commits far under the WAL payload cap, so a refusal
        // here is a real failure (the unwrap), never the store limit that
        // `rung_setup` reports — chunking is what keeps the ladder clear of
        // that limit.
        const CHUNK: i64 = 50_000;
        for start in (1..=n).step_by(CHUNK as usize) {
            let end = (start + CHUNK - 1).min(n);
            conn.query(&format!(
                "UNWIND range({start}, {end}) AS i CREATE (a:N {{v: i}})-[:R]->(b:N {{v: i}})"
            ))
            .unwrap();
        }
        let started = std::time::Instant::now();
        let uncancelled = conn.query(query).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(uncancelled.rows, vec![vec![Value::Int(n)]]);
        Some(((db, conn), elapsed))
    });
    assert_uncancelled_outlasts_floor(uncancelled_elapsed, stop, "one-hop fold");

    // The fold observes cancellation through its sampled per-candidate/
    // per-edge checks, so it returns well before the whole O(nodes) walk
    // completes.
    assert_cancels_promptly(
        &mut conn,
        query,
        uncancelled_elapsed,
        "one-hop fold",
        "the fold loop itself is not observing cancellation",
    );
}

/// Cancellation must be observed *inside* a recursive variable-length walk
/// (ADR-0111), not only at clause boundaries or in flat per-row loops. The
/// graph is a low-degree chain: every recursion frame of the walk iterates
/// exactly one neighbour, so a *per-frame* sampling window never accumulates
/// enough ticks to check the token — only a statement-wide window shared by
/// all frames of `walk` observes the cancellation while the walk is still
/// running. The comparative bound below is what makes this discriminating:
/// with per-frame sampling the cancelled run would take about as long as the
/// un-cancelled walk (the token is first re-checked at the clause boundary /
/// aggregate after the walk returns), failing the bound.
#[test]
fn cancelling_inside_a_var_length_walk_errors_promptly() {
    // A chain of `n` nodes, each linked to the next by one `:NEXT` edge, so
    // every frame of the var-length walk has out-degree one. `n` stays below
    // the 1024-tick sampling window and the walk uses a deep exact hop count,
    // so with a *per-frame* window no single frame — not the start-node scan,
    // not any walk frame, not the tiny aggregate — ever accumulates enough
    // ticks to check the token: the counterfactual per-frame policy observes
    // the cancellation only at the clause boundary after the whole walk.
    // The hop count (not `n`, which the sampling-window invariant pins below
    // 1024) escalates until the un-cancelled walk provably outlasts the
    // cancel latency at this compilation profile (see the calibration note
    // at the top of the file). Edges are built in chunks behind a property
    // index to keep setup sub-quadratic.
    let n: i64 = 900;
    // Hop counts stay below `n` so `n - hops` start nodes always remain.
    const HOPS_SIZES: [i64; 4] = [100, 200, 400, 800];
    // The ladder reaches 800 hops, above the 500-hop default
    // traversal-depth admission limit (LABS-610): this test's workload is
    // a legitimate long walk, so it opts in. The graph the walk runs on is
    // rung-invariant — only the query's hop count varies — so it is built
    // once, outside the ladder; every rung's control and the cancelled run
    // below execute on this one store. Edges are built in chunks behind a
    // property index to keep setup sub-quadratic.
    let db = Database::open_with(
        ":memory:",
        OpenOptions {
            max_traversal_depth: Some(800),
            ..Default::default()
        },
    )
    .unwrap();
    let mut conn = db.connect().unwrap();
    conn.query("CREATE INDEX chain_v FOR (c:C) ON (c.v)")
        .unwrap();
    conn.query(&format!(
        "UNWIND range(0, {}) AS i CREATE (:C {{v: i}})",
        n - 1
    ))
    .unwrap();
    const CHUNK: i64 = 250;
    for start in (0..n - 1).step_by(CHUNK as usize) {
        let end = (start + CHUNK).min(n - 1);
        let matches = (start..=end)
            .map(|v| format!("(n{v}:C {{v: {v}}})"))
            .collect::<Vec<_>>()
            .join(", ");
        let creates = (start..end)
            .map(|v| format!("(n{v})-[:NEXT]->(n{})", v + 1))
            .collect::<Vec<_>>()
            .join(", ");
        conn.query(&format!("MATCH {matches} CREATE {creates}"))
            .unwrap();
    }
    // Exactly `hops` hops from each chain position: `n - hops` start nodes
    // reach that depth, and the walk explores ~n*hops hops to find them.
    let (query, uncancelled_elapsed, stop) = calibrate(HOPS_SIZES.iter().copied(), |hops| {
        let query = format!("MATCH (a:C)-[:NEXT*{hops}..{hops}]->(b:C) RETURN count(b) AS n");
        let expected = Value::Int(n - hops);
        let started = std::time::Instant::now();
        let uncancelled = conn.query(&query).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(uncancelled.rows, vec![vec![expected]]);
        Some((query, elapsed))
    });
    assert_uncancelled_outlasts_floor(uncancelled_elapsed, stop, "var-length walk");

    // The walk observes cancellation through the statement-wide sampling
    // window shared by every recursion frame, so it returns well before the
    // whole O(chain * hops) exploration completes (each frame ticks only
    // once, so per-frame windows never fire and the token is observed only
    // after the walk returns — see the doc comment above).
    assert_cancels_promptly(
        &mut conn,
        &query,
        uncancelled_elapsed,
        "var-length walk",
        "the recursive walk frames are not sharing one statement-wide cancellation window",
    );
}

/// Cancellation must be observed *inside* a shortest-path search (ADR-0111,
/// ADR-0189), not once per BFS layer. Both ends of the `MATCH` pattern are
/// bound, so the search is the pair search's bidirectional BFS. Each end
/// heads its own two-level fan of `FAN * FAN` leaves, unreachable from the
/// other, so the search walks both fans before it finds no path: three BFS
/// layers a side, each of them large. A search that ticked once per layer
/// would sample the token a handful of times, far below the 1024-tick
/// window, and observe the cancellation only after the search returns; the
/// comparative bound below catches that.
#[test]
fn cancelling_inside_a_shortest_path_search_errors_promptly() {
    // Each end heads its own two-level fan of `fan * fan` leaves. The fan
    // width escalates until the un-cancelled search provably outlasts the
    // cancel latency at this compilation profile (see the calibration note
    // at the top of the file); the three-layer fan shape the counterfactual
    // argument below relies on is unchanged by the width. The widest rung's
    // second-level fan is one statement creating `fan * fan` nodes and
    // relationships, so past some width its commit record crosses the WAL
    // payload cap — from there no wider fan can be committed, and the
    // ladder asserts on the widest rung that fits.
    let query = "MATCH (a:A), (b:B) MATCH p = shortestPath((a)-[*]-(b)) RETURN count(p) AS n";
    let ((_db, mut conn), uncancelled_elapsed, stop) =
        calibrate([300, 600, 1200].into_iter(), |fan| {
            let db = Database::open(":memory:").unwrap();
            let mut conn = db.connect().unwrap();
            for label in ["A", "B"] {
                rung_setup(
                    &mut conn,
                    &format!(
                        "CREATE (root:{label}) WITH root UNWIND range(1, {fan}) AS i \
                         CREATE (root)-[:R]->(hub) WITH hub UNWIND range(1, {fan}) AS j \
                         CREATE (hub)-[:R]->()"
                    ),
                    &format!("shortest-path fan setup at width {fan}"),
                )?;
            }
            let started = std::time::Instant::now();
            let uncancelled = conn.query(query).unwrap();
            let elapsed = started.elapsed();
            assert_eq!(uncancelled.rows, vec![vec![Value::Int(0)]]);
            Some(((db, conn), elapsed))
        });
    assert_uncancelled_outlasts_floor(uncancelled_elapsed, stop, "shortest-path search");

    // The search ticks once per relationship it follows, so it returns
    // within one sampling window of the cancel, well before both fans are
    // walked.
    assert_cancels_promptly(
        &mut conn,
        query,
        uncancelled_elapsed,
        "shortest-path search",
        "the search is not observing cancellation per relationship",
    );
}

/// Cancellation must be observed *inside* the predicate-filtered shortest-path
/// enumeration (ADR-0111, ADR-0186), not between its per-length rounds. A
/// path-level predicate replaces the route's BFS with a trail walk: on a dense
/// mesh every extra length multiplies the trails by the mesh degree, so one
/// length costs minutes while the query walks the whole 1..32 hop range. The
/// cancel must therefore land inside one length's enumeration and be observed
/// there — a walk that only checked between lengths would not return for hours.
#[test]
fn cancelling_inside_a_path_predicate_shortest_path_errors_promptly() {
    // 40 mesh nodes with both directions on every pair (1560 relationships)
    // plus an unreachable `:T` target, so no trail of any length ends the
    // search early.
    const MESH: i64 = 40;
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    conn.query(&format!(
        "UNWIND range(1, {MESH}) AS i CREATE (:M {{v: i}})"
    ))
    .unwrap();
    conn.query(&format!(
        "UNWIND range(1, {MESH}) AS i UNWIND range(1, {MESH}) AS j WITH i, j \
         WHERE i <> j MATCH (a:M {{v: i}}), (b:M {{v: j}}) CREATE (a)-[:R]->(b)"
    ))
    .unwrap();
    conn.query("CREATE (:T)").unwrap();

    let query = "MATCH (a:M {v: 1}), (t:T) \
                 MATCH p = shortestPath((a)-[*]->(t)) \
                 WHERE NONE(n IN nodes(p) WHERE n.v = 2) RETURN count(p) AS n";
    let (outcome, elapsed) = run_cancelled(&mut conn, query);

    let error = outcome.unwrap_err();
    assert_cancelled(&error, "predicate search");
    assert!(
        elapsed < Duration::from_secs(2),
        "cancelled predicate search took {elapsed:?}, far longer than the cancel latency"
    );

    // The connection stays usable after the cancelled search.
    let result = conn.query("RETURN 1 AS one").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
}

/// Cancellation must be observed *inside* constraint validation (ADR-0111,
/// ADR-0174): `CREATE CONSTRAINT` over a large label re-checks every node
/// of the label, so without a per-entity check in the recheck loop the
/// statement cannot be stopped until the whole validation returns.
///
/// The workload is sized so the un-cancelled recheck takes seconds even on
/// a fast machine, while the cancelled run is the cancel latency plus one
/// 1024-entity sampling window — orders of magnitude less on any runner.
/// The cancelled run is therefore asserted against a generous absolute cap,
/// not a ratio of the un-cancelled time: on a slow, loaded CI runner the
/// cancelling thread's short sleep can stretch to a large fraction of a
/// small workload's runtime (observed on windows-latest: a 20 ms sleep
/// landing ~700 ms into a 1.4 s recheck), which breaks any ratio bound no
/// matter how healthy the engine is. The test stays discriminating because
/// a recheck loop that stops calling `cancel_tick` never observes the token
/// at all — nothing checks it after validation — so the cancelled
/// statement would run the full recheck and *succeed*, failing the error
/// assertion below (and blowing past the cap on any runner slow enough to
/// reach the error at all).
#[test]
fn cancelling_a_constraint_recheck_errors_promptly() {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    // One million nodes: the un-cancelled recheck below takes seconds even
    // on a fast machine, so the 20 ms cancel latency lands deep inside the
    // recheck loop no matter how badly the runner starves the cancelling
    // thread. Nodes are created in chunks to keep each setup statement's
    // row buffer the size the other tests already use.
    let n: i64 = 1_000_000;
    const CHUNK: i64 = 100_000;
    for start in (1..=n).step_by(CHUNK as usize) {
        let end = (start + CHUNK - 1).min(n);
        conn.query(&format!(
            "UNWIND range({start}, {end}) AS i CREATE (:P {{id: i}})"
        ))
        .unwrap();
    }
    let ddl = "CREATE CONSTRAINT p_id FOR (n:P) REQUIRE n.id IS UNIQUE";

    // The un-cancelled control: the same workload completes and validates,
    // and takes long enough that the cancel below must land inside the
    // recheck loop rather than before the statement or after it.
    let started = std::time::Instant::now();
    conn.query(ddl).unwrap();
    let uncancelled_elapsed = started.elapsed();
    assert!(
        uncancelled_elapsed > Duration::from_millis(80),
        "un-cancelled constraint recheck finished in {uncancelled_elapsed:?}; too fast \
         to prove that the recheck loop observes cancellation"
    );
    conn.query("DROP CONSTRAINT p_id").unwrap();

    let (outcome, elapsed) = run_cancelled(&mut conn, ddl);

    let error = outcome.unwrap_err();
    assert_cancelled(&error, "constraint recheck");
    // The recheck loop samples the token once per 1024 entities, so after
    // the cancel lands the loop exits within one sampling window and the
    // whole cancelled run is the cancel latency plus that window — well
    // under a second even on the slowest CI runner observed (757 ms there,
    // vs a 1.4 s un-cancelled recheck of a workload one tenth this size).
    // Ten seconds leaves that observation 13x of headroom while still
    // failing if the loop observes cancellation only at the clause
    // boundary: the un-cancelled recheck of this workload takes longer
    // than the cap on such hardware.
    assert!(
        elapsed < Duration::from_secs(10),
        "cancelled constraint recheck took {elapsed:?}; the recheck loop itself is \
         not observing cancellation (un-cancelled run: {uncancelled_elapsed:?})"
    );

    // The cancelled DDL committed nothing, and the connection stays usable.
    let result = conn
        .query("SHOW CONSTRAINTS YIELD name RETURN name")
        .unwrap();
    assert!(
        result.rows.is_empty(),
        "the cancelled DDL left no constraint"
    );
    let result = conn.query("RETURN 1 AS one").unwrap();
    assert_eq!(result.rows, vec![vec![Value::Int(1)]]);
}
