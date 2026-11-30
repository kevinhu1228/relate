//! The Vortex store attached to a live database answers every read as the
//! row store does: commits after the attach feed the store's delta overlay,
//! so the attached store keeps answering (ADR-0665's versioning step 1).
//! The store's set and aggregate arms are gone (ADR-0734 point 3): equality
//! seeks and the aggregate ladder run the engine's own routes.

use std::sync::Arc;

use relate::Database;
use relate_core::Value;
use relate_executor::{Graph, VortexStore};

/// Ten `N` nodes, `x` 1..=10.
fn seeded() -> Database {
    let db = Database::open(":memory:").unwrap();
    let mut conn = db.connect().unwrap();
    for x in 1..=10i64 {
        conn.query(&format!("CREATE (:N {{x: {x}}})")).unwrap();
    }
    drop(conn);
    db
}

fn attach(db: &Database) -> Arc<VortexStore> {
    let graph: &Graph = db.sol_graph();
    let store = Arc::new(VortexStore::from_graph(graph, graph.commit_ts()).unwrap());
    assert!(
        graph.attach_prop_store(store.clone()),
        "a store is already attached"
    );
    store
}

#[test]
fn writes_after_the_attach_stay_answer_correct() {
    // Step 1 of the versioning design: commits after the attach feed the
    // store's delta overlay, so the attached store keeps answering. The
    // same script runs against an unattached twin — every answer must match.
    let script = [
        "MATCH (n:N {x: 3}) SET n.x = 99",
        "MATCH (n) WHERE n.x = 99 RETURN n.x AS x",
        "MATCH (n) WHERE n.x = 3 RETURN n.x AS x",
        "CREATE (:N {x: 42})",
        "MATCH (n) WHERE n.x = 42 RETURN n.x AS x",
        "MATCH (n:N {x: 5}) DELETE n",
        "MATCH (n) WHERE n.x = 5 RETURN n.x AS x",
        "MATCH (n) WHERE n.x > 90 RETURN n.x AS x",
        "MATCH (n:N) RETURN count(n.x) AS c",
    ];
    let run = |db: &Database| -> Vec<Vec<Value>> {
        let mut conn = db.connect().unwrap();
        script
            .iter()
            .flat_map(|q| conn.query(q).unwrap().rows)
            .collect()
    };
    let attached_db = seeded();
    attach(&attached_db);
    let mut conn = attached_db.connect().unwrap();
    let mut attached: Vec<Vec<Value>> = Vec::new();
    for q in &script {
        attached.extend(conn.query(q).unwrap().rows);
    }
    drop(conn);
    let plain = run(&seeded());
    assert_eq!(
        attached, plain,
        "the attached store answers as the row store"
    );
}
