//! PROFILE names the path that served a vector `SEARCH` (ADR-0705): the
//! packed matrix, or the `Value` sweep it declines to. The two return
//! identical answers, so the plan is the one place the choice is visible.
//!
//! Run with `cargo run -p relate --example profile_vector_scan`.

use relate::{Database, PlanNode, Result};

const SEARCH: &str = "PROFILE MATCH (d:Doc) \
     SEARCH d IN (VECTOR INDEX doc_emb FOR [1.0, 0.0] LIMIT 2) SCORE AS s \
     RETURN d.id AS id, s";

/// `(matrix, value_scan)` over every operator of a PROFILE tree.
fn scans(node: &PlanNode) -> (u64, u64) {
    let own = node
        .metrics
        .as_ref()
        .map_or((0, 0), |m| (m.vector_scan.matrix, m.vector_scan.value_scan));
    node.children
        .iter()
        .map(scans)
        .fold(own, |a, b| (a.0 + b.0, a.1 + b.1))
}

fn main() -> Result<()> {
    let db = Database::open(":memory:")?;
    let mut conn = db.connect()?;
    conn.query(
        "CREATE VECTOR INDEX doc_emb FOR (d:Doc) ON d.emb OPTIONS \
         {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'cosine'}}",
    )?;
    conn.query(
        "CREATE (:Doc {id: 1, emb: vector([1.0, 0.0], 2, FLOAT32)}), \
         (:Doc {id: 2, emb: vector([0.0, 1.0], 2, FLOAT32)})",
    )?;

    // A committed, FLOAT32 store: the matrix answers.
    let served = conn.query(SEARCH)?;
    let root = served.plan_root().expect("PROFILE stamps the plan");
    assert_eq!(scans(root), (1, 0));

    // An uncommitted write in the view makes the matrix decline: the same
    // statement is now a `Value` sweep, with the same rows.
    conn.begin()?;
    conn.query("CREATE (:Scratch)")?;
    let declined = conn.query(SEARCH)?;
    conn.rollback()?;
    assert_eq!(declined.rows, served.rows);
    let root = declined.plan_root().expect("PROFILE stamps the plan");
    assert_eq!(scans(root), (0, 1));

    Ok(())
}
