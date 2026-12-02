//! ADR-0734 point 2's loader, end to end: a parquet-wide restore with the
//! vortex-store opt-in fills the row-group column source straight from the
//! shards while still filling the compact records (the double write), so a
//! store-on reopen answers every node property exactly as a store-off reopen
//! — on the Native and the Memory VFS — and a WAL replay after the checkpoint
//! keeps the store and the compact records agreeing.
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
        !db.vortex_store_attached(),
        "the column source is the one store tier — no graph-built store attaches"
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
        !db.vortex_store_attached(),
        "the source serves, the graph-built store does not attach"
    );

    // The source's first group holds the three checkpointed rows (ids 0..3);
    // its decoded ages must equal the checked-pointed compact records'.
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
