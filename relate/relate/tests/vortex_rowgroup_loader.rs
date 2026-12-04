//! ADR-0734 points 2 and 8's loader, end to end: a parquet-wide restore with
//! the vortex-store opt-in fills the row-group column source straight from
//! the shards and installs the compact records with the residual keys alone,
//! so a store-on reopen answers every node property exactly as a store-off
//! reopen — on the Native and the Memory VFS — and a WAL replay after the
//! checkpoint keeps the store and the compact records agreeing. The load runs
//! on the load pool with the same table at any worker count, and the attached
//! column source is the store tier `vortex_store_attached` reports.
//!
//! A file of its own: the negative control (a store-off open in the same
//! process) relies on the preview Once staying unset, the process-global
//! opt-in's rule.

#![cfg(feature = "vortex-store")]

use std::sync::Arc;

use relate::{Database, OpenOptions, Value};
use relate_storage::{MemoryVfs, Vfs};

fn store_on() -> OpenOptions {
    OpenOptions {
        vortex_store: true,
        ..Default::default()
    }
}

/// One open's `(id, properties)` for every live node, id-ordered.
fn nodes(db: &Database) -> Vec<(Value, Value)> {
    let mut conn = db.connect().unwrap();
    let result = conn
        .query("MATCH (n) RETURN id(n) AS id, properties(n) AS props ORDER BY id(n)")
        .unwrap();
    result
        .rows
        .into_iter()
        .map(|row| (row[0].clone(), row[1].clone()))
        .collect()
}

/// Write a small graph with id gaps (a mid-range node deleted) and every
/// promoted type beside a residual list property, then checkpoint it.
fn seed_and_checkpoint(db: &Database) {
    let mut conn = db.connect().unwrap();
    conn.query(
        "CREATE (:N {age: 10, score: 1.5, ok: true, name: 'a', tags: [1, 2]}), \
               (:N {age: 20, score: 2.5, ok: false, name: 'b', tags: [3]}), \
               (:N {age: 30, score: 3.5, ok: true, name: 'c', tags: [4]}), \
               (:N {age: 40, score: 4.5, ok: false, name: 'd', tags: [5]}), \
               (:N {age: 50, score: 5.5, ok: true, name: 'e', tags: []}), \
               (:N {age: 60, score: 6.5, ok: false, name: 'f', tags: [6, 7]})",
    )
    .unwrap();
    // The id gap: nothing at this node's id survives.
    conn.query("MATCH (n:N) WHERE n.age = 20 OR n.age = 50 DETACH DELETE n")
        .unwrap();
    db.checkpoint().unwrap();
}

/// A store-off reopen and a store-on reopen answer every node property the
/// same, over a checkpoint carrying id gaps, every promoted type (Bool, Int,
/// Float, Utf8) and a residual JSON key. The store-on open also proves the
/// loader attached a part.
fn assert_roundtrip(open: impl Fn(OpenOptions) -> Database) {
    {
        let db = open(OpenOptions::default());
        seed_and_checkpoint(&db);
    }
    let off = nodes(&open(OpenOptions::default()));
    assert!(!off.is_empty());

    let db = open(store_on());
    assert_eq!(db.column_source_parts(), 1, "one parquet-wide node part");
    assert!(
        db.vortex_store_attached(),
        "the column source is the one store tier and the reported one"
    );
    let on = nodes(&db);
    assert_eq!(on, off, "every node property equals its store-off value");
}

#[test]
fn loader_roundtrip_native_vfs_answers_as_store_off() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    assert_roundtrip(|opts| Database::open_with(&uri, opts).unwrap());
}

#[test]
fn loader_roundtrip_memory_vfs_answers_as_store_off() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    assert_roundtrip(|opts| Database::open_vfs(Arc::clone(&vfs), opts).unwrap());
}

/// A store-on reopen of a checkpoint plus a replayed WAL tail: the source's
/// decoded columns answer the checkpointed rows exactly as the compact
/// records do, and the replayed rows (checkpoint floor above the snapshot)
/// are present in the live graph.
#[test]
fn loader_wal_replay_keeps_store_and_compact_records_agreeing() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    {
        let db = Database::open_vfs(Arc::clone(&vfs), OpenOptions::default()).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query("CREATE (:N {age: 10}), (:N {age: 20}), (:N {age: 30})")
            .unwrap();
        db.checkpoint().unwrap();
        // Above the checkpoint floor: these rows reach the reopen through the
        // WAL alone, so the store never sees them on this open.
        conn.query("CREATE (:N {age: 40}), (:N {age: 50})").unwrap();
    }
    let db = Database::open_vfs(Arc::clone(&vfs), store_on()).unwrap();
    assert_eq!(db.column_source_parts(), 1, "the checkpointed node part");
    assert!(
        db.vortex_store_attached(),
        "the source serves and is the reported store tier"
    );

    // The source's first group holds the three checkpointed rows (ids 0..3);
    // their ages live in the source alone (the compact records keep the
    // residual keys), so the decoded column is the rows' only copy.
    let source_ages = db
        .column_source_group_values(0, "age", 0)
        .unwrap()
        .expect("the part carries age");
    assert_eq!(
        source_ages,
        vec![Value::Int(10), Value::Int(20), Value::Int(30)]
    );
    let mut conn = db.connect().unwrap();
    let rows = conn
        .query("MATCH (n) RETURN n.age AS age ORDER BY age")
        .unwrap();
    let ages: Vec<Value> = rows.rows.into_iter().map(|row| row[0].clone()).collect();
    // The replayed rows survive, and the checkpointed rows read the source's
    // values: the two tiers agree over the whole graph.
    assert_eq!(
        ages,
        vec![
            Value::Int(10),
            Value::Int(20),
            Value::Int(30),
            Value::Int(40),
            Value::Int(50),
        ]
    );
}

/// A checkpoint of `rows` `:N` nodes carrying `age = i`, parquet-wide.
fn seed_rows_and_checkpoint(db: &Database, rows: i64) {
    let mut conn = db.connect().unwrap();
    conn.query(&format!(
        "UNWIND range(0, {}) AS i CREATE (:N {{age: i}})",
        rows - 1
    ))
    .unwrap();
    db.checkpoint().unwrap();
}

/// Every part's row groups, each group's decoded `age` values — the table
/// shape two opens must agree on. The read past the last group is the typed
/// out-of-range refusal that ends the walk.
fn row_group_tables(db: &Database) -> Vec<Vec<Vec<Value>>> {
    (0..db.column_source_parts())
        .map(|part| {
            let mut groups = Vec::new();
            loop {
                match db.column_source_group_values(part, "age", groups.len()) {
                    Ok(Some(values)) => groups.push(values),
                    Ok(None) => break,
                    Err(error) => {
                        assert!(
                            error.to_string().contains("is out of range"),
                            "unexpected read past the last row group: {error}"
                        );
                        break;
                    }
                }
            }
            groups
        })
        .collect()
}

/// The checkpoint's count, sum and bounds over `age`.
fn node_answers(db: &Database) -> Vec<Vec<Value>> {
    let mut conn = db.connect().unwrap();
    conn.query(
        "MATCH (n:N) RETURN count(n) AS c, sum(n.age) AS s, min(n.age) AS lo, max(n.age) AS hi",
    )
    .unwrap()
    .rows
}

/// The store-on node-part load runs on the load pool: the same checkpoint
/// opened with one and with four load threads builds identical row-group
/// tables (the batch order is the file's at every worker count) and answers
/// every query the same.
#[test]
fn loader_threads_rebuild_the_same_row_group_tables_and_answers() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open(&uri).unwrap();
        // Three store row groups over twenty parquet row groups.
        seed_rows_and_checkpoint(&db, 20_000);
    }
    let open = |threads: usize| {
        Database::open_with(
            &uri,
            OpenOptions {
                vortex_store: true,
                load_threads: Some(threads),
                ..Default::default()
            },
        )
        .unwrap()
    };
    let (one_tables, one_answer) = {
        let db = open(1);
        (row_group_tables(&db), node_answers(&db))
    };
    let (four_tables, four_answer) = {
        let db = open(4);
        (row_group_tables(&db), node_answers(&db))
    };
    assert!(
        !one_tables.is_empty(),
        "the checkpoint restored a parquet-wide node part"
    );
    // The measured row-group size: 20,000 rows seal as 8192, 8192 and 3616.
    let group_sizes: Vec<usize> = one_tables.iter().flatten().map(Vec::len).collect();
    assert_eq!(
        group_sizes,
        vec![8192, 8192, 3616],
        "the measured 8192-row groups"
    );
    assert_eq!(
        one_tables, four_tables,
        "the same row-group tables at 1 and 4 load threads"
    );
    assert_eq!(
        one_answer, four_answer,
        "the same query answers at 1 and 4 load threads"
    );
}

/// ADR-0734 point 8's drop, end to end: a parquet-wide restore with the
/// opt-in installs the compact records with the residual keys alone — no
/// promoted key of the part is present in any of them — and every node read
/// still answers the store-off value.
#[test]
fn drop_compact_records_hold_only_residual_keys_and_reads_match_store_off() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open(&uri).unwrap();
        seed_and_checkpoint(&db);
    }
    let promoted = ["age", "score", "ok", "name"];
    // The store-off truth, read before the store-on open takes the lease.
    let off = {
        let db = Database::open(&uri).unwrap();
        (nodes(&db), queries(&db))
    };

    let db = Database::open_with(&uri, store_on()).unwrap();
    assert_eq!(db.column_source_parts(), 1, "one parquet-wide node part");
    let ids = {
        let mut conn = db.connect().unwrap();
        conn.query("MATCH (n:N) RETURN id(n) AS id ORDER BY id(n)")
            .unwrap()
            .rows
            .into_iter()
            .map(|row| match &row[0] {
                Value::Int(id) => *id,
                other => panic!("a node id is not an integer: {other:?}"),
            })
            .collect::<Vec<i64>>()
    };
    assert_eq!(ids.len(), 4, "the checkpoint keeps four rows");

    for &id in &ids {
        let keys = db.compact_prop_keys(id).expect("a restored row is visible");
        for key in promoted {
            assert!(
                !keys.iter().any(|present| present == key),
                "node {id} keeps the promoted key {key} in its compact record"
            );
        }
        assert!(
            keys.iter().any(|present| present == "tags"),
            "node {id} keeps its residual key"
        );
    }

    assert_eq!(
        nodes(&db),
        off.0,
        "every node read returns the store-off value"
    );
    assert_eq!(
        queries(&db),
        off.1,
        "every probe returns the store-off value"
    );
}

/// The two read shapes a store tier changes: a WHERE filter (the columnar
/// predicate read) and a RETURN projection (the materialization).
fn queries(db: &Database) -> Vec<Vec<Vec<String>>> {
    let shapes = [
        "MATCH (n:N) WHERE n.age >= 20 AND n.name <> 'skip' RETURN id(n) AS id ORDER BY id(n)",
        "MATCH (n:N) RETURN n.age AS age, n.score AS score, n.name AS name ORDER BY age",
    ];
    let mut conn = db.connect().unwrap();
    shapes
        .iter()
        .map(|cypher| {
            conn.query(cypher)
                .unwrap_or_else(|error| panic!("query failed: {cypher}: {error}"))
                .rows
                .into_iter()
                .map(|row| row.iter().map(ToString::to_string).collect())
                .collect()
        })
        .collect()
}

/// The attached column source is the store tier the CLI's store note and the
/// serve banner report: `vortex_store_attached` covers it, so a parquet-wide
/// store-on open says so.
#[test]
fn attach_report_names_a_parquet_wide_column_source_store() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    {
        let db = Database::open(&uri).unwrap();
        seed_and_checkpoint(&db);
    }
    let db = Database::open_with(&uri, store_on()).unwrap();
    assert_eq!(db.column_source_parts(), 1, "one parquet-wide node part");
    assert!(
        db.vortex_store_attached(),
        "the CLI's store note and the serve banner report the attached column source"
    );
}
