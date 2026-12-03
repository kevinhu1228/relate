//! PROFILE names the path that served a vector SEARCH (ADR-0705): the
//! packed matrix, or the `Value` sweep it declines to. The answers of the
//! two are identical by design, so the plan is the one place the choice is
//! observable — the benchmark suite's matrix-off arm asserts on it.
//!
//! Each declining shape (a view with uncommitted writes, a relationship
//! index, a multi-label index, a vector the matrix cannot pack exactly)
//! must report `value_scan`, the control must report `matrix`, and the
//! syntactic perturbations of one search must report the same path.

use relate::{Connection, Value};
use relate_model::wire::plan_keys;

use crate::common;

/// `(matrix, value_scan)` summed over every operator of a PROFILE tree.
fn scans(result: &relate::QueryResult) -> (u64, u64) {
    let plan = common::plan::plan(result);
    (
        common::plan::tree_metric(plan, |m| m.vector_scan.matrix),
        common::plan::tree_metric(plan, |m| m.vector_scan.value_scan),
    )
}

/// The operator carrying the vector-scan group, and its wire args.
fn scanning_node(result: &relate::QueryResult) -> &relate::PlanNode {
    common::plan::find_node_where(common::plan::plan(result), |node| {
        common::plan::metrics(node).is_some_and(|m| m.vector_scan.ran())
    })
    .expect("an operator reports the vector scan")
}

fn store(label: &str) -> Connection {
    let mut c = common::connection();
    c.query(&format!(
        "CREATE VECTOR INDEX idx_{label} FOR (n:{label}) ON (n.emb) WITH [n.grp] \
         OPTIONS {{indexConfig: {{`vector.dimensions`: 4, \
         `vector.similarity_function`: 'cosine'}}}}"
    ))
    .unwrap();
    c.query(&format!(
        "UNWIND range(0, 19) AS i CREATE (:{label} {{id: i, grp: i % 2, \
         emb: vector([toFloat(i % 5) / 4.0, 0.5, toFloat(i % 3) / 2.0, 0.25], 4, FLOAT32)}})"
    ))
    .unwrap();
    c
}

fn search(label: &str) -> String {
    format!(
        "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
         FOR [1.0, 0.5, 0.0, 0.25] LIMIT 5) SCORE AS s RETURN n.id AS id, s"
    )
}

#[test]
fn an_unpended_float32_search_reports_the_matrix() {
    let mut c = store("PathMatrixDoc");
    let result = c.query(&search("PathMatrixDoc")).unwrap();
    assert_eq!(scans(&result), (1, 0));
    let node = scanning_node(&result);
    assert_eq!(
        common::wire_arg(node, plan_keys::VECTOR_SCAN_MATRIX),
        Some(Value::Int(1))
    );
    assert_eq!(
        common::wire_arg(node, plan_keys::VECTOR_SCAN_VALUE),
        Some(Value::Int(0)),
        "the group names both paths, a zero included"
    );
}

#[test]
fn an_uncommitted_write_in_the_view_reports_the_value_scan() {
    let mut c = store("PathPendingDoc");
    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    let result = c.query(&search("PathPendingDoc")).unwrap();
    c.rollback().unwrap();
    assert_eq!(scans(&result), (0, 1));
    assert_eq!(
        common::wire_arg(scanning_node(&result), plan_keys::VECTOR_SCAN_VALUE),
        Some(Value::Int(1))
    );
}

#[test]
fn a_multi_label_index_reports_the_value_scan() {
    let mut c = common::connection();
    c.query(
        "CREATE VECTOR INDEX idx_multi FOR (n:PathAlpha|PathBeta) ON n.emb \
         OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'cosine'}}",
    )
    .unwrap();
    c.query(
        "CREATE (:PathAlpha {emb: vector([1.0, 0.0], 2, FLOAT32)}), \
         (:PathBeta {emb: vector([0.5, 0.5], 2, FLOAT32)})",
    )
    .unwrap();
    let result = c
        .query(
            "PROFILE MATCH (n:PathAlpha) SEARCH n IN (VECTOR INDEX idx_multi FOR [1.0, 0.0] \
             LIMIT 2) RETURN n",
        )
        .unwrap();
    // The label-restricted window may widen and scan again; every scan is
    // a `Value` sweep, none the matrix's.
    let (matrix, value_scan) = scans(&result);
    assert_eq!(matrix, 0);
    assert!(value_scan >= 1, "the index scanned: {value_scan}");
}

#[test]
fn a_relationship_index_reports_the_value_scan() {
    let mut c = common::connection();
    c.query(
        "CREATE VECTOR INDEX idx_rel FOR ()-[r:PATHREL]->() ON r.vec \
         OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'cosine'}}",
    )
    .unwrap();
    c.query(
        "CREATE (:A)-[:PATHREL {vec: vector([1.0, 0.0], 2, FLOAT32)}]->(:B), \
         (:A)-[:PATHREL {vec: vector([0.0, 1.0], 2, FLOAT32)}]->(:B)",
    )
    .unwrap();
    let result = c
        .query(
            "PROFILE MATCH ()-[r:PATHREL]->() SEARCH r IN (VECTOR INDEX idx_rel FOR [1.0, 0.0] \
             LIMIT 2) RETURN r",
        )
        .unwrap();
    assert_eq!(scans(&result), (0, 1));
}

#[test]
fn a_vector_the_matrix_cannot_pack_exactly_reports_the_value_scan() {
    let label = "PathInexactDoc";
    let mut c = store(label);
    // 0.1 is not an f32: the packed row would not be the stored value.
    c.query(&format!(
        "CREATE (:{label} {{id: 99, grp: 0, emb: vector([0.1, 0.5, 0.25, 0.25], 4, FLOAT64)}})"
    ))
    .unwrap();
    let result = c.query(&search(label)).unwrap();
    assert_eq!(scans(&result), (0, 1));
}

/// One search's spellings land on one path: the plain form, a `$param`
/// query vector, and the filtered form (the pre-ranking `WHERE`), each over
/// the matrix-served store, and each over the declined (pending-write) view.
#[test]
fn syntactic_perturbations_of_one_search_report_the_same_path() {
    let label = "PathPerturbDoc";
    let mut c = store(label);
    let spellings = [
        search(label),
        format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} FOR $q LIMIT 5) \
             SCORE AS s RETURN n.id AS id, s"
        ),
        format!(
            "PROFILE MATCH (n:{label}) SEARCH n IN (VECTOR INDEX idx_{label} \
             FOR [1.0, 0.5, 0.0, 0.25] WHERE n.grp = 1 LIMIT 5) SCORE AS s RETURN n.id AS id, s"
        ),
    ];
    let q = Value::List([1.0, 0.5, 0.0, 0.25].map(Value::Float).to_vec().into());
    let run = |c: &mut Connection, statement: &str| {
        c.query_with_params(statement, common::params(&[("q", q.clone())]))
            .unwrap()
    };
    for statement in &spellings {
        assert_eq!(scans(&run(&mut c, statement)), (1, 0), "{statement}");
    }
    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    for statement in &spellings {
        assert_eq!(scans(&run(&mut c, statement)), (0, 1), "{statement}");
    }
    c.rollback().unwrap();
}

/// A statement with no vector scan carries no group on any operator.
#[test]
fn a_plan_without_a_vector_scan_emits_no_group() {
    let mut c = common::connection();
    c.query("CREATE (:Plain {id: 1})").unwrap();
    let result = c.query("PROFILE MATCH (n:Plain) RETURN n.id").unwrap();
    // The summed (0, 0) is the presence rule (the wire emits the
    // group's keys only when a counter holds), and the group's key
    // set is read from its one home: no operator carries any of it.
    assert_eq!(scans(&result), (0, 0));
    assert!(
        common::plan::find_node_where(common::plan::plan(&result), |node| {
            plan_keys::VECTOR_SCAN_GROUP_KEYS
                .iter()
                .any(|key| common::wire_arg(node, key).is_some())
        })
        .is_none(),
        "no operator carries the vector-scan group's keys"
    );
}

/// The `relate.plan/v1` document every binding hands out (Python, the C
/// ABI and the clients over it, MCP) carries the same counts under the
/// operator's `actual.vector_scan`, so the path is observable beyond the
/// wire args the CLI, HTTP and Bolt render.
#[test]
fn the_plan_document_names_the_path_under_actual() {
    fn group(doc: &serde_json::Value) -> Option<serde_json::Value> {
        let own = doc["actual"].get("vector_scan").cloned();
        own.or_else(|| doc["children"].as_array()?.iter().find_map(group))
    }
    let mut c = store("PathDocDoc");
    let served = c.query(&search("PathDocDoc")).unwrap();
    let doc = relate::plan_wire_json(&served).unwrap().expect("a plan");
    assert_eq!(
        group(&doc["root"]),
        Some(serde_json::json!({"matrix": 1, "value_scan": 0}))
    );

    c.begin().unwrap();
    c.query("CREATE (:Scratch)").unwrap();
    let declined = c.query(&search("PathDocDoc")).unwrap();
    c.rollback().unwrap();
    let doc = relate::plan_wire_json(&declined).unwrap().expect("a plan");
    assert_eq!(
        group(&doc["root"]),
        Some(serde_json::json!({"matrix": 0, "value_scan": 1}))
    );
}
