//! ADR-0703's open wiring, end to end: the opt-in attaches the store at
//! open, writes land while it is attached, and every read answers
//! unchanged. The reads here cannot prove WHICH tier answered them (the
//! compact records always can, by the seam's miss contract) — the delta
//! overlay's own behavior is pinned where it is observable, in the
//! executor-side dispatch tests (`graph/vortex_store/tests.rs`: a
//! write script vs an unattached twin). Compiled only behind the feature
//! it tests.
//!
//! A file of its own, not the shared integration binary: the negative
//! control below depends on the preview Once staying unset for this
//! process — the process-global opt-in's rule (a closed-gate test never
//! shares a binary with env-setting tests).

#![cfg(feature = "vortex-store")]

use relate::{Database, OpenOptions, Value};

#[test]
fn the_typed_field_attaches_the_store_and_answers_unchanged() {
    // The attach happens at open on the empty graph; the writes below
    // land while it is attached (ADR-0665's versioning step 1 feeds the
    // delta) — the wiring's contract in one pass, and the answers must
    // equal the compact records' own.
    let options = OpenOptions {
        vortex_store: true,
        ..Default::default()
    };
    let db = Database::open_with(":memory:", options).unwrap();
    assert!(db.vortex_store_attached());
    let mut conn = db.connect().unwrap();
    conn.query("CREATE (:Person {name: 'ann', age: 30}), (:Person {name: 'bob', age: 40})")
        .unwrap();

    // Point read through the seam, the equality seek, and the aggregate
    // folds — the answers are the compact records' own (the seam's
    // executor-side tests pin the parity; here the open wiring's contract
    // is that the shapes answer at all, unchanged).
    let point = conn
        .query("MATCH (p:Person {name: 'ann'}) RETURN p.age AS age")
        .unwrap();
    assert_eq!(point.rows[0][0], Value::Int(30));
    let folds = conn
        .query("MATCH (p:Person) RETURN min(p.age) AS lo, max(p.age) AS hi, count(p.age) AS n")
        .unwrap();
    assert_eq!(folds.rows[0][0], Value::Int(30));
    assert_eq!(folds.rows[0][1], Value::Int(40));
    assert_eq!(folds.rows[0][2], Value::Int(2));
}

/// ADR-0734 point 3: the store carries no equality arm, so a promoted-key
/// equality seek is served by the existing lazy postings. The answer — the
/// ids and the PROFILE operator — is the store-off open's own, proving the
/// deletion changed no result.
#[test]
fn retire_equality_seek_on_a_promoted_key_serves_the_index_route() {
    /// Every operator name of the plan, pre-order.
    fn operators(node: &relate::PlanNode, out: &mut Vec<String>) {
        out.push(node.operator.clone());
        for child in &node.children {
            operators(child, out);
        }
    }

    let statement = "PROFILE MATCH (p:Person {name: 'ann'}) RETURN id(p) AS id, p.age AS age";
    let run = |options: OpenOptions| {
        let db = Database::open_with(":memory:", options).unwrap();
        let mut conn = db.connect().unwrap();
        conn.query("CREATE (:Person {name: 'ann', age: 30}), (:Person {name: 'bob', age: 40})")
            .unwrap();
        let result = conn.query(statement).unwrap();
        let tree = result.plan_root().expect("PROFILE stamps the plan");
        let mut names = Vec::new();
        operators(tree, &mut names);
        (result.rows, names)
    };

    let (off_rows, off_operators) = run(OpenOptions::default());
    let (on_rows, on_operators) = run(OpenOptions {
        vortex_store: true,
        ..Default::default()
    });

    assert_eq!(on_rows.len(), 1, "one `ann` matches");
    assert_eq!(
        on_rows, off_rows,
        "the promoted-key seek serves the same ids"
    );
    assert_eq!(
        on_operators, off_operators,
        "the promoted-key seek reports the same PROFILE operators"
    );
    assert!(
        on_operators.iter().any(|op| op == "NodeByLabelScan"),
        "the equality seek runs on the label route: {on_operators:?}"
    );
}

#[test]
fn an_unopted_open_in_the_same_process_stays_default() {
    // The negative control: no field, no row — the compact records answer,
    // and the same process keeps an unopted open default.
    let db = Database::open(":memory:").unwrap();
    assert!(!db.vortex_store_attached());
    let mut conn = db.connect().unwrap();
    conn.query("CREATE (:Person {name: 'bob', age: 40})")
        .unwrap();
    let row = conn
        .query("MATCH (p:Person {name: 'bob'}) RETURN p.age AS age")
        .unwrap();
    assert_eq!(row.rows[0][0], Value::Int(40));
}
