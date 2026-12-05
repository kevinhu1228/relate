//! The binary companion (ADR-0424) prunes with estimated scores and
//! reranks exactly: every score a companion SEARCH returns is the `Value`
//! scan's score for that id, bit for bit, and with a rerank width that covers
//! the population the answer is the exact answer. The oracle is the `Value`
//! scan itself — the same statement inside a transaction that holds an
//! unrelated uncommitted write, which the companion (like the matrix)
//! declines. A seeded walk of writes checks the incremental refresh; at the
//! default width the answer is the exact top ten on clustered data and on a
//! low-dimensional corpus where more rows reach the bound than the width
//! (ADR-0784), with a recall floor on unstructured data; the `test-hooks`
//! served count proves the companion side ran.

use std::collections::{BTreeMap, BTreeSet};

use relate::{Connection, Database, Value};
use relate_executor::take_vector_companion_serves;
use relate_test_support::corpus;
use relate_test_support::rng::Rng;

use crate::common;

const DIM: usize = 128;
const WALK: &str = "CompanionWalkDoc";
const RECALL: &str = "CompanionRecallDoc";
const RECALL_DEFAULT: &str = "CompanionRecallDefaultDoc";
const PENDING: &str = "CompanionPendingDoc";

fn enable_companion() {
    common::companion::enable();
}

fn gaussian(rng: &mut Rng) -> f64 {
    let u1 = (rng.below(1 << 30) as f64 + 1.0) / ((1u64 << 30) as f64 + 1.0);
    let u2 = rng.below(1 << 30) as f64 / (1u64 << 30) as f64;
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// A vector with a per-coordinate offset and scale (not centred, anisotropic),
/// stored as `f32`-exact values.
fn vector(rng: &mut Rng) -> Value {
    Value::List(
        (0..DIM)
            .map(|i| {
                let offset = ((i * 31) % 11) as f64 - 5.0;
                let scale = 0.3 + ((i * 7919) % 97) as f64 / 97.0;
                Value::Float(f64::from((offset + scale * gaussian(&mut *rng)) as f32))
            })
            .collect::<Vec<_>>()
            .into(),
    )
}

fn group(rng: &mut Rng) -> Value {
    Value::String(if rng.below(2) == 0 { "a" } else { "b" }.into())
}

/// The one index-DDL builder every corpus here uses.
fn index_with(label: &str, metric: &str, expansion: f64) -> String {
    format!(
        "CREATE VECTOR INDEX doc_e IF NOT EXISTS FOR (n:{label}) ON (n.emb) WITH [n.grp] \
         OPTIONS {{indexConfig: {{`vector.dimensions`: {DIM}, \
         `vector.similarity_function`: '{metric}', \
         `vector.default_search_expansion_factor`: {expansion:.1}}}}}"
    )
}

fn index(label: &str, expansion: f64) -> String {
    index_with(label, "cosine", expansion)
}

fn create_with_dim(label: &str, dim: usize) -> String {
    format!("CREATE (:{label} {{id: $id, grp: $g, hits: 0, emb: vector($v, {dim}, FLOAT32)}})")
}

fn create(label: &str) -> String {
    create_with_dim(label, DIM)
}

fn unfiltered(label: &str) -> String {
    format!(
        "MATCH (n:{label}) SEARCH n IN (VECTOR INDEX doc_e FOR $q LIMIT $k) SCORE AS s \
         RETURN n.id AS id, s"
    )
}

fn filtered(label: &str) -> String {
    format!(
        "MATCH (n:{label}) \
         SEARCH n IN (VECTOR INDEX doc_e FOR $q WHERE n.grp = $g LIMIT $k) SCORE AS s \
         RETURN n.id AS id, s"
    )
}

/// One indexed row of a `dim`-dimension index: the `create_with_dim(label,
/// dim)` parameter contract, shared by every corpus in this file.
fn insert_with_dim(c: &mut Connection, label: &str, id: i64, v: Value, g: Value, dim: usize) {
    let p = common::params(&[("id", Value::Int(id)), ("v", v), ("g", g)]);
    c.query_with_params(&create_with_dim(label, dim), p)
        .unwrap();
}

fn insert(c: &mut Connection, label: &str, id: i64, v: Value, g: Value) {
    insert_with_dim(c, label, id, v, g, DIM);
}

fn populate(c: &mut Connection, label: &str, rng: &mut Rng, n: i64) {
    for id in 0..n {
        insert(c, label, id, vector(rng), group(rng));
    }
}

/// With a rerank width far above the population the answer is the exact
/// answer — same ids, same order, same score bits — through a seeded walk of
/// writes (creates, vector rewrites, unrelated property writes, label drops
/// and re-adds, deletes), filtered and unfiltered, and the companion served.
#[test]
fn a_wide_rerank_answers_exactly_through_a_write_walk() {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(WALK, 1000.0)).unwrap();
    let mut rng = Rng(0x5eed_c0a1_1e55);
    let mut next_id = 60i64;
    populate(&mut c, WALK, &mut rng, next_id);
    take_vector_companion_serves(WALK);
    for step in 0..60 {
        let id = Value::Int(rng.below(next_id as u64) as i64);
        match rng.below(8) {
            0 | 1 => {
                let p = common::params(&[
                    ("id", Value::Int(next_id)),
                    ("v", vector(&mut rng)),
                    ("g", group(&mut rng)),
                ]);
                c.query_with_params(&create(WALK), p).unwrap();
                next_id += 1;
            }
            2 | 3 => {
                c.query_with_params(
                    &format!("MATCH (n {{id: $id}}) SET n.emb = vector($v, {DIM}, FLOAT32)"),
                    common::params(&[("id", id), ("v", vector(&mut rng))]),
                )
                .unwrap();
            }
            4 => {
                c.query_with_params(
                    "MATCH (n {id: $id}) SET n.hits = n.hits + 1",
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            5 => {
                c.query_with_params(
                    &format!("MATCH (n:{WALK} {{id: $id}}) REMOVE n:{WALK}"),
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            6 => {
                c.query_with_params(
                    &format!("MATCH (n {{id: $id}}) SET n:{WALK}"),
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
            _ => {
                c.query_with_params(
                    "MATCH (n {id: $id}) DETACH DELETE n",
                    common::params(&[("id", id)]),
                )
                .unwrap();
            }
        }
        for k in [1i64, 5, 30] {
            let q = vector(&mut rng);
            let g = group(&mut rng);
            common::vector::assert_paths_agree(
                &mut c,
                &unfiltered(WALK),
                &filtered(WALK),
                &q,
                &g,
                step,
                k,
            );
        }
    }
    assert!(
        take_vector_companion_serves(WALK) > 0,
        "the companion answered the searches"
    );
}

/// The exact answer over `n` rows for `q`: its `id → score bits` map and the
/// exact top-10 id set — the one recall definition both runs share.
fn exact_top10(
    c: &mut Connection,
    label: &str,
    q: Value,
    n: i64,
) -> (BTreeMap<i64, u64>, BTreeSet<i64>) {
    let everything = common::params(&[("q", q), ("k", Value::Int(n))]);
    let exact = common::declined_answer(c, &unfiltered(label), &everything);
    let exact_by_id = exact.iter().copied().collect();
    let top = exact.iter().take(10).map(|(id, _)| *id).collect();
    (exact_by_id, top)
}

/// One recall run over 1500 random anisotropic vectors: for 25 queries,
/// every id the companion returns carries the exact score the `Value` scan
/// gives that id (bit for bit), a filtered search returns only rows that pass
/// the filter, and the companion served. Returns the measured recall@10
/// against the exact top 10; the caller decides whether to assert on it.
fn recall_run(label: &str, expansion: f64) -> f64 {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(label, expansion)).unwrap();
    let mut rng = Rng(0x0dd_ba11_5eed);
    let n = 1500;
    populate(&mut c, label, &mut rng, n);
    take_vector_companion_serves(label);
    let (mut hit, mut total) = (0usize, 0usize);
    for _ in 0..25 {
        let q = vector(&mut rng);
        let ten = common::params(&[("q", q.clone()), ("k", Value::Int(10))]);
        let got = common::answer(&mut c, &unfiltered(label), &ten);
        // The exact scores of every row, for the comparison.
        let (exact_by_id, top) = exact_top10(&mut c, label, q.clone(), n);
        for (id, bits) in &got {
            assert_eq!(
                exact_by_id.get(id),
                Some(bits),
                "id {id} carries its exact score"
            );
        }
        hit += got.iter().filter(|(id, _)| top.contains(id)).count();
        total += 10;
        let fi = common::params(&[
            ("q", q),
            ("k", Value::Int(10)),
            ("g", Value::String("a".into())),
        ]);
        for (id, _) in common::answer(&mut c, &filtered(label), &fi) {
            let group = c
                .query_with_params(
                    &format!("MATCH (n:{label} {{id: $id}}) RETURN n.grp AS g"),
                    common::params(&[("id", Value::Int(id))]),
                )
                .unwrap();
            assert_eq!(
                group.rows[0][0],
                Value::String("a".into()),
                "id {id} passes the filter"
            );
        }
    }
    assert!(
        take_vector_companion_serves(label) > 0,
        "the companion answered"
    );
    let recall = hit as f64 / total as f64;
    println!("companion recall@10 at expansion {expansion} over {n} x {DIM}: {recall:.3}");
    recall
}

/// A rerank width of 40 keeps most of the exact top 10 on this set, and every
/// returned score is exact. The set is adversarial (random anisotropic
/// vectors have no neighbor structure), which is why the width is wide.
#[test]
fn a_wide_rerank_keeps_recall_and_exact_scores() {
    let recall = recall_run(RECALL, 40.0);
    assert!(recall >= 0.9, "recall@10 {recall}");
}

/// At the stored default width (3.0, raised to the companion's floor of 6) the
/// companion's scores are exact, the filter semantics hold, and the sound
/// closing pass returns the exact top ten up to the estimator's stated error
/// (ADR-0424). This is the unstructured set the old capped pass scored 0.87 on;
/// the sound pass recovers the neighbours the cap dropped, so the documented
/// floor is 0.98 (the measured floor on this corpus is reported below).
#[test]
fn the_default_rerank_width_keeps_exact_scores_and_filter_semantics() {
    let recall = recall_run(RECALL_DEFAULT, 3.0);
    assert!(
        recall >= 0.98,
        "recall@10 at the default width on unstructured data: {recall}"
    );
}

/// The rerank guarantee (ADR-0424) at the DDL-default width: on a corpus
/// where the estimate window cannot separate the top ten — two dimensions
/// make the estimator's error large, and the clustered ranks sit close
/// together, so many more rows than the stage-1 width pass the upper-bound
/// bar — the returned id set is exactly the exact top ten. The replaced
/// capped closing pass reranked only the printed width's worth of those rows
/// and dropped true neighbours (measured recall 0.600 on this shape); this
/// test fails on it.
#[test]
fn the_default_width_returns_the_exact_top_ten_when_many_rows_reach_the_bar() {
    enable_companion();
    const LABEL: &str = "CompanionAmbiguous";
    const SMALL_DIM: usize = 2;
    const CLUSTERS: usize = 20;
    const PER_CLUSTER: usize = 50;
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&format!(
        "CREATE VECTOR INDEX doc_e IF NOT EXISTS FOR (n:{LABEL}) ON (n.emb) \
         WITH [n.grp] OPTIONS {{indexConfig: {{`vector.dimensions`: {SMALL_DIM}, \
         `vector.similarity_function`: 'cosine', \
         `vector.default_search_expansion_factor`: 3.0}}}}"
    ))
    .unwrap();
    let mut rng = Rng(0x0dd_ba11_a6b1);
    // Well-separated centres, every point its centre plus a rank-scaled
    // noise: within a cluster the top ten are only slightly better than the
    // rest, which is where a noisy estimate and a capped rerank lose them.
    let rows: Vec<Vec<f64>> = corpus::clustered(
        CLUSTERS * PER_CLUSTER,
        SMALL_DIM,
        CLUSTERS,
        0x0dd_ba11_a6b1,
        20.0,
        0.001,
    )
    .into_iter()
    .map(|row| row.into_iter().map(f64::from).collect())
    .collect();
    for (id, v) in rows.iter().enumerate() {
        insert_with_dim(
            &mut c,
            LABEL,
            id as i64,
            common::floats(v),
            Value::String("a".into()),
            SMALL_DIM,
        );
    }
    let n = rows.len() as i64;
    take_vector_companion_serves(LABEL);
    for query_index in 0..8 {
        let base = &rows[(query_index * 37) % rows.len()];
        let query: Vec<f64> = base
            .iter()
            .map(|&x| x + 0.05 * gaussian(&mut rng))
            .collect();
        let q = common::floats(&query);
        let p = common::params(&[("q", q.clone()), ("k", Value::Int(n))]);
        let exact: Vec<i64> = common::declined_answer(&mut c, &unfiltered(LABEL), &p)
            .into_iter()
            .take(10)
            .map(|(id, _)| id)
            .collect();
        let p = common::params(&[("q", q), ("k", Value::Int(10))]);
        let got: Vec<i64> = common::answer(&mut c, &unfiltered(LABEL), &p)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            got, exact,
            "query {query_index}: the default-width answer is the exact top ten"
        );
    }
    assert!(
        take_vector_companion_serves(LABEL) > 0,
        "the companion answered"
    );
}

/// The expansion factor's domain (ADR-0424): an out-of-range value is the
/// typed `NumberOutOfRange` DDL rejection — never a silent clamp or a
/// saturating rerank width — and the documented ceiling itself is admitted.
#[test]
fn an_outsized_expansion_factor_is_a_typed_ddl_error() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    let create = |expansion: f64| {
        format!(
            "CREATE VECTOR INDEX doc_exp FOR (n:ExpansionDoc) ON (n.emb) \
             OPTIONS {{indexConfig: {{`vector.dimensions`: {DIM}, \
             `vector.similarity_function`: 'cosine', \
             `vector.default_search_expansion_factor`: {expansion:.1}}}}}"
        )
    };
    for bad in [0.0, 1_000_000.0] {
        let error = c.query(&create(bad)).expect_err("out-of-range is rejected");
        assert!(
            format!("{error}").contains("NumberOutOfRange"),
            "{bad} rejection is typed: {error}"
        );
    }
    // The ceiling is admitted and the index builds.
    c.query(&create(1000.0)).expect("the ceiling is admitted");
}

/// A view with an uncommitted write is declined to the exact path: the
/// answer is the exact one and the companion does not serve it.
#[test]
fn an_uncommitted_write_declines_to_the_exact_scan() {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&index(PENDING, 3.0)).unwrap();
    let mut rng = Rng(0x7e57_0001);
    populate(&mut c, PENDING, &mut rng, 80);
    let q = vector(&mut rng);
    let p = common::params(&[("q", q), ("k", Value::Int(5))]);
    take_vector_companion_serves(PENDING);
    let pending = common::declined_answer(&mut c, &unfiltered(PENDING), &p);
    assert_eq!(take_vector_companion_serves(PENDING), 0, "declined");
    let control = common::answer(&mut c, &unfiltered(PENDING), &p);
    assert_eq!(pending, control, "the declined answer is the exact one");
    assert_eq!(
        take_vector_companion_serves(PENDING),
        1,
        "the control is served"
    );
}

/// The rerank guarantee on a corpus with real neighbour structure: at the
/// DDL-default width the search returns exactly the exact top ten, with
/// exact scores. Random vectors have no structure, so this corpus is
/// clustered: every point is its cluster's centre plus noise scaled by its
/// rank, and a query sits at a centre. The true top 10 are the ten lowest
/// ranks of one cluster, separated by a clear distance gap, which is what a
/// real embedding neighbourhood looks like to the scan.
const CLUSTER_DOC: &str = "CompanionClusterDoc";
const CLUSTERS: usize = 20;
const PER_CLUSTER: i64 = 100;

/// A deterministic cluster centre: an anisotropic pseudo-random direction
/// whose norm dwarfs every in-cluster rank offset, so clusters never mix.
fn cluster_center(cluster: usize) -> Vec<f64> {
    let mut rng = Rng(0xc1u64 ^ (cluster as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    (0..DIM).map(|_| 20.0 * gaussian(&mut rng)).collect()
}

/// One cluster point: the centre plus `rank`-scaled noise, so its distance
/// from the centre grows monotonically with the rank.
fn cluster_point(rng: &mut Rng, center: &[f64], rank: i64) -> Value {
    Value::List(
        center
            .iter()
            .map(|&c| Value::Float(f64::from((c + 0.5 * rank as f64 * gaussian(rng)) as f32)))
            .collect::<Vec<_>>()
            .into(),
    )
}

#[test]
fn the_default_rerank_width_keeps_recall_at_or_above_the_bar() {
    enable_companion();
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    // The same default expansion factor a DDL-default index stores (3.0),
    // raised to the companion's measured floor of 6.
    c.query(&index_with(CLUSTER_DOC, "euclidean", 3.0)).unwrap();
    let mut rng = Rng(0xc105_7e12_5eed);
    let centers: Vec<Vec<f64>> = (0..CLUSTERS).map(cluster_center).collect();
    let mut next_id = 0i64;
    for center in &centers {
        for rank in 0..PER_CLUSTER {
            insert(
                &mut c,
                CLUSTER_DOC,
                next_id,
                cluster_point(&mut rng, center, rank),
                Value::String("a".into()),
            );
            next_id += 1;
        }
    }
    take_vector_companion_serves(CLUSTER_DOC);
    // The insert loop's own counter is the authoritative row count.
    let n = next_id;
    for center in &centers {
        let mut query = center.to_vec();
        for x in &mut query {
            *x += 0.05 * gaussian(&mut rng);
        }
        let q = common::floats(&query);
        let ten = common::params(&[("q", q.clone()), ("k", Value::Int(10))]);
        let got = common::answer(&mut c, &unfiltered(CLUSTER_DOC), &ten);
        // The exact answer over the population, and its top ten in the
        // scan's order (score descending, id ascending on ties).
        let all = common::params(&[("q", q), ("k", Value::Int(n))]);
        let exact = common::declined_answer(&mut c, &unfiltered(CLUSTER_DOC), &all);
        let exact_top: Vec<i64> = exact.iter().take(10).map(|(id, _)| *id).collect();
        let got_top: Vec<i64> = got.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            got_top, exact_top,
            "the default width returns exactly the exact top ten on clustered data"
        );
        // Every returned score is the exact score's bits.
        for (id, bits) in &got {
            assert_eq!(
                exact.iter().find(|(x, _)| x == id).map(|(_, b)| b),
                Some(bits),
                "id {id} carries its exact score"
            );
        }
    }
    assert!(
        take_vector_companion_serves(CLUSTER_DOC) > 0,
        "the companion answered"
    );
}
