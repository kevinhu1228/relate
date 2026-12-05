//! Measurement-only recall/latency sweep for the binary companion (ADR-0424):
//! **never runs in CI** — every test here is `#[ignore]`d, because it builds
//! large corpora and, for the real-embedding arm, reads a data file outside
//! the repository.
//!
//! Run the synthetic sweep:
//!
//! ```text
//! CARGO_TARGET_DIR=target-subst cargo test --release -p relate-executor \
//!   vector_rabitq_sweep -- --ignored --nocapture
//! ```
//!
//! The real-embedding arm reads a row-major `f32` file named
//! `embeddings.f32` from `RELATE_COMPANION_SWEEP_DATA` (the private vector
//! benchmark cache: Cohere Embed v3 English, 1024 dims). `_ROWS` (default
//! 100000), `_DIM` (1024) and `_QUERIES` (200, taken after the indexed rows)
//! override its shape.
//!
//! Both closing passes are measured: the **sound** one the scan now runs
//! (rerank every row whose upper bound reaches the exact bar, recomputing the
//! bar) and the **capped** one it replaced (the best `width` such rows). The
//! quantizer, estimator, `TopWindow`, rerank width, rank bar, cosine score
//! and upper-bound policy are the production ones, so the comparison isolates
//! the closing policy.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use relate_test_support::corpus::{anisotropic, centroid, clustered, gaussian, iso};

use crate::exec::candidates::{ranked_better_cmp, TopWindow};
use crate::exec::vector::{companion_width, estimate_upper, finite_or_infinity, rank_bar};
use crate::vector_config::StorableMetric;
use crate::vector_rabitq::{
    padded_dim, quantize_row, CompanionQuery, Estimate, Rotation, RowScalars, Scratch,
};
use crate::vector_similarity::cosine_score;

const LIMIT: usize = 10;

/// The cosine index metric every arm ranks by.
const METRIC: StorableMetric = StorableMetric::Cosine;

/// One corpus row set plus its quantized form.
struct Built {
    dim: usize,
    rows: Vec<Vec<f32>>,
    centroid: Vec<f32>,
    rot: Rotation,
    codes: Vec<(Vec<u64>, RowScalars)>,
}

impl Built {
    fn build(rows: Vec<Vec<f32>>, seed: u64) -> Self {
        let dim = rows[0].len();
        let centroid = centroid(&rows);
        let rot = Rotation::new(dim, seed);
        let words = padded_dim(dim) / 64;
        let mut scratch = Scratch::new(padded_dim(dim));
        let codes = rows
            .iter()
            .map(|row| {
                let mut bits = vec![0u64; words];
                let scalars = quantize_row(&rot, &centroid, row, &mut bits, &mut scratch)
                    .expect("sweep corpora are codable");
                (bits, scalars)
            })
            .collect();
        Self {
            dim,
            rows,
            centroid,
            rot,
            codes,
        }
    }

    fn query(&self, q: &[f64], seed: u64) -> CompanionQuery {
        CompanionQuery::new(&self.rot, &self.centroid, q, seed).expect("codable query")
    }

    fn estimate(&self, query: &CompanionQuery, i: usize) -> Estimate {
        query.cosine(&self.codes[i].0, &self.codes[i].1)
    }

    fn exact(&self, q: &[f64], i: usize) -> f64 {
        let row = &self.rows[i];
        let (mut dot, mut na, mut nq) = (0.0f64, 0.0f64, 0.0f64);
        for (&x, &y) in row.iter().zip(q) {
            dot += f64::from(x) * y;
            na += f64::from(x) * f64::from(x);
            nq += y * y;
        }
        dot / (na.sqrt() * nq.sqrt())
    }

    /// The exact top-`LIMIT` ids by the engine's cosine score and ranking
    /// order (the rounded score, id ascending on ties), brute force.
    fn exact_top(&self, q: &[f64]) -> Vec<usize> {
        let mut scored: Vec<(usize, f64)> = (0..self.rows.len())
            .map(|i| (i, cosine_score(self.exact(q, i))))
            .collect();
        scored.sort_by(|a, b| ranked_better_cmp(b.1, b.0 as i64, a.1, a.0 as i64));
        scored.into_iter().take(LIMIT).map(|(i, _)| i).collect()
    }
}

struct Run {
    ids: Vec<usize>,
    stage1: Duration,
    closing: Duration,
    closing_reranks: usize,
    /// Rows whose upper bound reached the *initial* exact bar (before any
    /// closing rerank); the cap reranks at most `width` of them.
    initial_passers: usize,
    skipped: bool,
}

/// Stage 1's shared product: the estimated window, the largest error seen,
/// and — for the capped arm — every row's estimate.
struct Stage1 {
    width: usize,
    survivors: TopWindow,
    estimates: Option<Vec<Estimate>>,
    max_err: f64,
    elapsed: Duration,
}

/// Stage 1 for both arms: the best `width` by estimate rank, with the largest
/// error (the sound arm's separation test) and optionally every estimate (the
/// capped arm's retained copy).
fn stage1(built: &Built, query: &CompanionQuery, expansion: f64, collect: bool) -> Stage1 {
    let t0 = Instant::now();
    let width = companion_width(expansion, LIMIT, built.rows.len());
    let mut survivors = TopWindow::vector_window(width);
    let mut estimates = collect.then(|| Vec::with_capacity(built.rows.len()));
    let mut max_err = 0.0f64;
    for i in 0..built.rows.len() {
        let e = built.estimate(query, i);
        max_err = max_err.max(finite_or_infinity(e.err));
        if let Some(all) = estimates.as_mut() {
            all.push(e);
        }
        survivors.push(e.rank, i as i64);
    }
    Stage1 {
        width,
        survivors,
        estimates,
        max_err,
        elapsed: t0.elapsed(),
    }
}

/// Score `i` into the window and record it as stage-2 reranked.
fn rerank_exact(
    built: &Built,
    q: &[f64],
    top: &mut TopWindow,
    reranked: &mut HashSet<i64>,
    i: usize,
) {
    if reranked.insert(i as i64) {
        top.push(cosine_score(built.exact(q, i)), i as i64);
    }
}

/// Score `i` into the window without retaining it: the sound arm's closing
/// pass visits each row once, so it needs no visit set (ADR-0555).
fn rescore_exact(built: &Built, q: &[f64], top: &mut TopWindow, i: usize) {
    top.push(cosine_score(built.exact(q, i)), i as i64);
}

/// Stage 2 for both arms: seed the exact window from the estimated survivors.
fn seed_top(built: &Built, q: &[f64], survivors: TopWindow) -> (TopWindow, HashSet<i64>) {
    let mut top = TopWindow::vector_window(LIMIT);
    let mut reranked = HashSet::new();
    for (id, _) in survivors.into_sorted_rows() {
        rerank_exact(built, q, &mut top, &mut reranked, id as usize);
    }
    (top, reranked)
}

fn into_run(
    top: TopWindow,
    stage1: Duration,
    closing: Duration,
    closing_reranks: usize,
    initial_passers: usize,
    skipped: bool,
) -> Run {
    Run {
        ids: top
            .into_sorted_rows()
            .into_iter()
            .map(|(id, _)| id as usize)
            .collect(),
        stage1,
        closing,
        closing_reranks,
        initial_passers,
        skipped,
    }
}

/// The current (sound) policy: stage 1 keeps the best `width` by estimate,
/// stage 2 reranks them exactly, the closing pass rescores every row whose
/// upper bound reaches the bar, re-reading the bar after each rerank — and is
/// skipped when the window provably separates the top-k (the window's worst
/// rank plus the largest error stays below the exact bar).
fn sound_run(built: &Built, query: &CompanionQuery, q: &[f64], expansion: f64) -> Run {
    let first = stage1(built, query, expansion, false);
    let window_rank = first.survivors.worst_score();
    let (mut top, reranked) = seed_top(built, q, first.survivors);
    let t1 = Instant::now();
    let initial_bar = top.worst_score().map(|s| rank_bar(METRIC, s));
    let separated = match (initial_bar, window_rank) {
        (Some(_), None) => true,
        (Some(bar), Some(window_rank)) => window_rank + first.max_err < bar,
        (None, _) => false,
    };
    let mut closing_reranks = 0;
    let mut initial_passers = 0;
    if !separated {
        for i in 0..built.rows.len() {
            if reranked.contains(&(i as i64)) {
                continue;
            }
            let upper = estimate_upper(built.estimate(query, i));
            if initial_bar.is_none_or(|bar| upper >= bar) {
                initial_passers += 1;
            }
            let live_bar = top.worst_score().map(|s| rank_bar(METRIC, s));
            if live_bar.is_none_or(|bar| upper >= bar) {
                rescore_exact(built, q, &mut top, i);
                closing_reranks += 1;
            }
        }
    }
    let closing = t1.elapsed();
    into_run(
        top,
        first.elapsed,
        closing,
        closing_reranks,
        initial_passers,
        separated,
    )
}

/// The replaced (capped) policy: retain all estimates, then rerank at most
/// `width` rows with the highest upper bound.
fn capped_run(built: &Built, query: &CompanionQuery, q: &[f64], expansion: f64) -> Run {
    let first = stage1(built, query, expansion, true);
    let (mut top, reranked) = seed_top(built, q, first.survivors);
    let t1 = Instant::now();
    let bar = top.worst_score().map(|s| rank_bar(METRIC, s));
    let mut near = TopWindow::vector_window(first.width);
    let mut initial_passers = 0;
    for (i, e) in first
        .estimates
        .expect("the capped arm retains every estimate")
        .iter()
        .enumerate()
    {
        let upper = estimate_upper(*e);
        if !reranked.contains(&(i as i64)) && bar.is_none_or(|bar| upper >= bar) {
            initial_passers += 1;
            near.push(upper, i as i64);
        }
    }
    let mut closing_reranks = 0;
    for (id, _) in near.into_sorted_rows() {
        rescore_exact(built, q, &mut top, id as usize);
        closing_reranks += 1;
    }
    let closing = t1.elapsed();
    into_run(
        top,
        first.elapsed,
        closing,
        closing_reranks,
        initial_passers,
        false,
    )
}

fn recall(got: &[usize], want: &[usize]) -> f64 {
    let want: HashSet<usize> = want.iter().copied().collect();
    got.iter().filter(|id| want.contains(id)).count() as f64 / want.len() as f64
}

/// A query near `row`: each coordinate plus a Gaussian jitter.
fn query_from(row: &[f32], jitter: f64, state: &mut u64) -> Vec<f64> {
    row.iter()
        .map(|&v| f64::from(v) + jitter * gaussian(state))
        .collect()
}

// ---- reporting -----------------------------------------------------------

struct Cell {
    corpus: String,
    dim: usize,
    n: usize,
    expansion: f64,
    sound_recall: f64,
    capped_recall: f64,
    sound_ms: f64,
    capped_ms: f64,
    sound_extra: usize,
    capped_extra: usize,
    sound_close_ms: f64,
    sound_skips: usize,
    sound_passers: usize,
    capped_passers: usize,
}

/// The ground truth is computed once per query and reused across the width
/// sweep; the runs themselves are fresh.
fn measure_all(corpus: &str, built: &Built, queries: &[Vec<f64>], expansions: &[f64]) -> Vec<Cell> {
    let wants: Vec<Vec<usize>> = queries.iter().map(|q| built.exact_top(q)).collect();
    let mut cells = Vec::new();
    for &expansion in expansions {
        let mut sound_recall = 0.0;
        let mut capped_recall = 0.0;
        let mut sound_us = 0u128;
        let mut capped_us = 0u128;
        let mut sound_close_us = 0u128;
        let mut sound_extra = 0usize;
        let mut capped_extra = 0usize;
        let mut sound_skips = 0usize;
        let mut sound_passers = 0usize;
        let mut capped_passers = 0usize;
        for (qi, q) in queries.iter().enumerate() {
            let query = built.query(q, qi as u64);
            let sound = sound_run(built, &query, q, expansion);
            let capped = capped_run(built, &query, q, expansion);
            sound_recall += recall(&sound.ids, &wants[qi]);
            capped_recall += recall(&capped.ids, &wants[qi]);
            sound_us += (sound.stage1 + sound.closing).as_micros();
            sound_close_us += sound.closing.as_micros();
            capped_us += (capped.stage1 + capped.closing).as_micros();
            sound_extra += sound.closing_reranks;
            capped_extra += capped.closing_reranks;
            sound_skips += usize::from(sound.skipped);
            sound_passers += sound.initial_passers;
            capped_passers += capped.initial_passers;
        }
        let n = queries.len() as f64;
        cells.push(Cell {
            corpus: corpus.into(),
            dim: built.dim,
            n: built.rows.len(),
            expansion,
            sound_recall: sound_recall / n,
            capped_recall: capped_recall / n,
            sound_ms: sound_us as f64 / n / 1000.0,
            capped_ms: capped_us as f64 / n / 1000.0,
            sound_extra: (sound_extra as f64 / n).round() as usize,
            capped_extra: (capped_extra as f64 / n).round() as usize,
            sound_close_ms: sound_close_us as f64 / n / 1000.0,
            sound_skips,
            sound_passers: (sound_passers as f64 / n).round() as usize,
            capped_passers: (capped_passers as f64 / n).round() as usize,
        });
    }
    cells
}

fn print_cells(cells: &[Cell]) {
    println!(
        "{:<11} {:>5} {:>8} {:>4} {:>8} {:>8} {:>9} {:>9} {:>8} {:>8} {:>8} {:>7} {:>8} {:>8}",
        "corpus",
        "dim",
        "n",
        "exp",
        "sound_r",
        "cap_r",
        "sound_ms",
        "cap_ms",
        "s_close",
        "s_extra",
        "c_extra",
        "s_skip",
        "s_pass",
        "c_pass"
    );
    for c in cells {
        println!(
            "{:<11} {:>5} {:>8} {:>4} {:>8.3} {:>8.3} {:>9.3} {:>9.3} {:>8.3} {:>8} {:>8} {:>7} {:>8} {:>8}",
            c.corpus,
            c.dim,
            c.n,
            c.expansion,
            c.sound_recall,
            c.capped_recall,
            c.sound_ms,
            c.capped_ms,
            c.sound_close_ms,
            c.sound_extra,
            c.capped_extra,
            c.sound_skips,
            c.sound_passers,
            c.capped_passers,
        );
    }
}

fn synth_sweep(dims: &[usize], sizes: &[usize], expansions: &[f64], queries: usize) {
    let mut cells = Vec::new();
    for &dim in dims {
        for &n in sizes {
            for (name, rows) in [
                ("iso", iso(n, dim, 0x5eed ^ (dim as u64) << 8 ^ n as u64)),
                (
                    "aniso",
                    anisotropic(n, dim, 0x5eed ^ (dim as u64) << 8 ^ n as u64),
                ),
                (
                    "clustered",
                    clustered(
                        n,
                        dim,
                        20,
                        0x5eed ^ (dim as u64) << 8 ^ n as u64,
                        20.0,
                        0.001,
                    ),
                ),
            ] {
                let built = Built::build(rows, 3);
                let mut state = 0x9e37u64;
                let queries: Vec<Vec<f64>> = (0..queries)
                    .map(|i| {
                        let base = &built.rows[(i * 7) % built.rows.len()];
                        query_from(base, 0.05, &mut state)
                    })
                    .collect();
                cells.extend(measure_all(name, &built, &queries, expansions));
            }
        }
    }
    print_cells(&cells);
}

/// A real-data arm's corpus rows, held-out query rows and dimension.
type RealData = (Vec<Vec<f32>>, Vec<Vec<f64>>, usize);

/// A numeric env knob: absent means `default`; a present-but-malformed value
/// aborts the measurement naming it (a measurement harness never silently
/// measures a different shape than the operator asked for).
fn env_usize(name: &str, default: usize) -> usize {
    match std::env::var(name) {
        Ok(raw) => raw
            .parse()
            .unwrap_or_else(|_| panic!("{name}={raw:?} is not a non-negative integer")),
        Err(std::env::VarError::NotPresent) => default,
        Err(std::env::VarError::NotUnicode(_)) => panic!("{name} is not valid UTF-8"),
    }
}

fn read_real_data() -> Option<RealData> {
    let dir = std::env::var("RELATE_COMPANION_SWEEP_DATA").ok()?;
    let dim = env_usize("RELATE_COMPANION_SWEEP_DIM", 1024);
    let rows = env_usize("RELATE_COMPANION_SWEEP_ROWS", 100_000);
    let nq = env_usize("RELATE_COMPANION_SWEEP_QUERIES", 200);
    let path = std::path::Path::new(&dir).join("embeddings.f32");
    let bytes = std::fs::read(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    let (chunks, tail) = bytes.as_chunks::<4>();
    assert!(tail.is_empty(), "the f32 file length is a multiple of 4");
    let values: Vec<f32> = chunks.iter().map(|c| f32::from_le_bytes(*c)).collect();
    let need = (rows + nq) * dim;
    assert!(
        values.len() >= need,
        "{} holds {} f32, need {} for {} + {} rows at dim {}",
        dir,
        values.len(),
        need,
        rows,
        nq,
        dim
    );
    let corpus = (0..rows)
        .map(|i| values[i * dim..(i + 1) * dim].to_vec())
        .collect();
    let queries = (rows..(rows + nq))
        .map(|i| {
            values[i * dim..(i + 1) * dim]
                .iter()
                .map(|&v| f64::from(v))
                .collect()
        })
        .collect();
    Some((corpus, queries, dim))
}

#[test]
#[ignore = "measurement sweep: builds large corpora; run with --ignored --nocapture"]
fn vector_rabitq_sweep_synthetic() {
    synth_sweep(
        &[128, 384, 1024],
        &[1_000, 10_000],
        &[6.0, 12.0, 24.0, 48.0],
        8,
    );
}

#[test]
#[ignore = "measurement sweep: large corpora; run with --ignored --nocapture"]
fn vector_rabitq_sweep_synthetic_large() {
    synth_sweep(&[384, 1024], &[100_000], &[6.0, 12.0, 24.0, 48.0], 5);
}

/// The low-dimensional cells the integration corpus is calibrated from: the
/// estimate's error is large there, so the cap drops neighbours at a small
/// population.
#[test]
#[ignore = "measurement sweep: small corpora; run with --ignored --nocapture"]
fn vector_rabitq_sweep_small_dims() {
    synth_sweep(&[2, 4, 8, 16], &[300, 1_000], &[6.0], 8);
}

#[test]
#[ignore = "measurement sweep: needs RELATE_COMPANION_SWEEP_DATA; run with --ignored --nocapture"]
fn vector_rabitq_sweep_real() {
    let Some((rows, queries, dim)) = read_real_data() else {
        eprintln!("RELATE_COMPANION_SWEEP_DATA unset or unreadable: real-data arm skipped");
        return;
    };
    println!(
        "real data: {} x {}, {} queries",
        rows.len(),
        dim,
        queries.len()
    );
    let built = Built::build(rows, 3);
    let cells = measure_all("cohere", &built, &queries, &[6.0, 12.0, 24.0, 48.0]);
    print_cells(&cells);
}
