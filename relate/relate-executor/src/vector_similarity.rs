//! CIP-121/CIP-214 vector similarity, matching Neo4j float32 rounding.
//! The stored vector-index option schema (the metric narrowing, the key
//! table, the one parse) lives in [`crate::vector_config`]; this module
//! owns the scoring kernels and the one candidate-coordinate reader
//! ([`CandidateCoords`], ADR-0706) every ranked scan scores through.

use relate_core::Value;
use relate_model::VectorCoords;

use crate::vector_config::StorableMetric;

fn round_f32(x: f64) -> f64 {
    x as f32 as f64
}
/// Eight independent dot-product accumulators. The split into lanes is the
/// only reordering versus a single-accumulator loop; it breaks the
/// serial dependency chain so the compiler can vectorize the loop. The
/// `round_f32` results are contract-identical to the sequential loop
/// (see the equivalence tests below, ADR-0256).
fn dot_unrolled(a: &[f64], b: &[f64]) -> f64 {
    let mut lanes = [0.0f64; 8];
    let mut i = 0;
    while i + 8 <= a.len() {
        lanes[0] += a[i] * b[i];
        lanes[1] += a[i + 1] * b[i + 1];
        lanes[2] += a[i + 2] * b[i + 2];
        lanes[3] += a[i + 3] * b[i + 3];
        lanes[4] += a[i + 4] * b[i + 4];
        lanes[5] += a[i + 5] * b[i + 5];
        lanes[6] += a[i + 6] * b[i + 6];
        lanes[7] += a[i + 7] * b[i + 7];
        i += 8;
    }
    let mut dot = lanes.iter().sum();
    while i < a.len() {
        dot += a[i] * b[i];
        i += 1;
    }
    dot
}

/// The scan score for the stored metric — the `Value`-coordinate entry
/// point of [`similarity`], the one kernel below both scan paths.
pub(crate) fn similarity_values(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    candidate: &[Value],
) -> Option<f64> {
    similarity(metric, query, candidate.len(), |i| {
        value_coord(&candidate[i])
    })
}

/// The scan score of one packed `f32` row (the vector matrix, ADR-0705, and
/// an `f32`-family `VECTOR` value): [`similarity_values`]' twin over a row of
/// f32-exact coordinates — one slice kernel ([`cosine_lanes_f32`],
/// [`euclidean_squared_lanes_f32`]) that keeps the eight-lane accumulation
/// order of the reader kernels, so the score is bit-identical. The row was
/// finiteness-checked when it was packed; the skip contracts left here are
/// the query's guards and the all-zero cosine candidate.
pub(crate) fn similarity_row(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    row: &[f32],
) -> Option<f64> {
    if !query_fits(query, row.len()) {
        return None;
    }
    match metric {
        StorableMetric::Cosine if query.zero => None,
        StorableMetric::Cosine => {
            let (dot, norm_sq) = cosine_lanes_f32(query.coords, row);
            cosine_from_parts(dot, norm_sq, query.norm)
        }
        StorableMetric::Euclidean => Some(euclidean_score(euclidean_squared_lanes_f32(
            query.coords,
            row,
        ))),
    }
}

/// The scan score of a packed `VECTOR` value's own coordinates
/// (ADR-0706): [`similarity_values`]' twin over the value's stored
/// family. The family is matched once per row: an `f32` buffer runs the one
/// slice kernel ([`similarity_row`] — the same kernel and order as a matrix
/// row, so the two scan paths differ only in locality); the other families
/// widen each coordinate (an `f32`-family coordinate's `f64` was the widen;
/// an integer coordinate's was `as f64`), so every score is bit-identical to
/// the `Value` walk's and needs no matrix to serve it.
pub(crate) fn similarity_coords(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    coords: &VectorCoords,
) -> Option<f64> {
    match coords.as_f32() {
        Some(row) => similarity_row(metric, query, row),
        None => similarity(metric, query, coords.len(), |i| Some(coords.coord_f64(i))),
    }
}

/// The query-side skip guard both score entry points share: a scan scores a
/// candidate only against a non-empty query of the candidate's length.
fn query_fits(query: &PreparedQuery<'_>, len: usize) -> bool {
    !query.coords.is_empty() && query.coords.len() == len
}

/// The one scan score (ADR-0705): the query's length and zero guards,
/// the exhaustive [`StorableMetric`] dispatch and the CIP-121/CIP-214
/// rounding chains, over a reader-parameterized coordinate source — the
/// `Value` walk's fallible [`value_coord`] or the packed row's
/// infallible widen. Monomorphized per entry point, so the two
/// coordinate sources keep their own codegen and stay bit-identical by
/// construction, not by maintenance. The skip contracts are [`query_fits`]
/// (an empty or length-mismatched query), a non-finite coordinate, and the
/// all-zero cosine candidate (the packed-row twin spells that last one in
/// [`cosine_from_parts`]); all skip (None). The zero-query guard is
/// cosine's only (a zero query has no direction; euclidean distance
/// stays defined).
fn similarity(
    metric: StorableMetric,
    query: &PreparedQuery<'_>,
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    if !query_fits(query, len) {
        return None;
    }
    match metric {
        StorableMetric::Cosine if query.zero => None,
        StorableMetric::Cosine => Some(cosine_score(cosine_lanes(
            query.coords,
            query.norm,
            len,
            reader,
        )?)),
        StorableMetric::Euclidean => Some(euclidean_score(euclidean_squared_lanes(
            query.coords,
            len,
            reader,
        )?)),
    }
}

/// The one eight-lane cosine pass (ADR-0705): dot lanes and
/// candidate-norm lanes over `len` coordinates, with `reader(i)` reading
/// the coordinate at `i` — the `Value` walk's fallible [`value_coord`]
/// or the packed row's infallible widen. Monomorphized per caller, so
/// each twin keeps its own codegen and the two spellings stay
/// bit-identical by construction, not by maintenance. The caller
/// guarantees `len == query.len()` ([`similarity`]'s length guard).
fn cosine_lanes(
    query: &[f64],
    query_norm: f64,
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    let mut dot = [0.0f64; 8];
    let mut norm = [0.0f64; 8];
    let mut any_nonzero = false;
    let mut i = 0;
    while i + 8 <= len {
        for lane in 0..8 {
            let c = reader(i + lane)?;
            dot[lane] += query[i + lane] * c;
            norm[lane] += c * c;
            any_nonzero |= c != 0.0;
        }
        i += 8;
    }
    let mut dot_sum: f64 = dot.iter().sum();
    let mut norm_sum: f64 = norm.iter().sum();
    while i < len {
        let c = reader(i)?;
        dot_sum += query[i] * c;
        norm_sum += c * c;
        any_nonzero |= c != 0.0;
        i += 1;
    }
    if !any_nonzero {
        return None;
    }
    Some(dot_sum / (query_norm * norm_sum.sqrt()))
}

/// [`cosine_lanes`] over an `f32` row: the dot and the row's squared norm in
/// one fused pass, each in the reader kernel's lane order, so the pair equals
/// the reader kernel's bit for bit. The caller guarantees
/// `query.len() == row.len()`.
fn cosine_lanes_f32(query: &[f64], row: &[f32]) -> (f64, f64) {
    let mut dot = [0.0f64; 8];
    let mut norm = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        for lane in 0..8 {
            let c = f64::from(rc[lane]);
            dot[lane] += qc[lane] * c;
            norm[lane] += c * c;
        }
    }
    let mut dot_sum: f64 = dot.iter().sum();
    let mut norm_sum: f64 = norm.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let c = f64::from(c);
        dot_sum += qv * c;
        norm_sum += c * c;
    }
    (dot_sum, norm_sum)
}

/// The cosine from a packed row's dot and squared norm, with the all-zero
/// candidate skip (`None`). The reader kernel reaches the same skip through
/// its per-coordinate `any_nonzero` flag; a squared `f32`-exact coordinate
/// cannot underflow in `f64`, so `norm_sq == 0.0` holds exactly when every
/// coordinate is zero and the two spellings agree on every row.
fn cosine_from_parts(dot: f64, norm_sq: f64, query_norm: f64) -> Option<f64> {
    if norm_sq == 0.0 {
        return None;
    }
    Some(cosine_score(dot / (query_norm * norm_sq.sqrt())))
}

/// [`euclidean_squared_lanes`] over an `f32` row (the same lanes and order).
fn euclidean_squared_lanes_f32(query: &[f64], row: &[f32]) -> f64 {
    let mut dist = [0.0f64; 8];
    let (q_blocks, q_tail) = query.as_chunks::<8>();
    let (r_blocks, r_tail) = row.as_chunks::<8>();
    for (qc, rc) in q_blocks.iter().zip(r_blocks) {
        for lane in 0..8 {
            let d = qc[lane] - f64::from(rc[lane]);
            dist[lane] += d * d;
        }
    }
    let mut sum: f64 = dist.iter().sum();
    for (&qv, &c) in q_tail.iter().zip(r_tail) {
        let d = qv - f64::from(c);
        sum += d * d;
    }
    sum
}

/// The one eight-lane squared-euclidean pass (ADR-0705), with the same
/// reader parameterization as [`cosine_lanes`].
fn euclidean_squared_lanes(
    query: &[f64],
    len: usize,
    reader: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    let mut dist = [0.0f64; 8];
    let mut i = 0;
    while i + 8 <= len {
        for lane in 0..8 {
            let c = reader(i + lane)?;
            let d = query[i + lane] - c;
            dist[lane] += d * d;
        }
        i += 8;
    }
    let mut dist_sum: f64 = dist.iter().sum();
    while i < len {
        let c = reader(i)?;
        let d = query[i] - c;
        dist_sum += d * d;
        i += 1;
    }
    Some(dist_sum)
}

/// The CIP-121 cosine score chain (ADR-0256): the kernel's raw cosine,
/// rounded to the float32 contract, mapped to `[0, 1]`, rounded again —
/// one spelling shared by the `Value` and packed-row dispatches, so the
/// user-visible score contract cannot drift between them (ADR-0705).
pub(crate) fn cosine_score(raw: f64) -> f64 {
    round_f32((round_f32(raw) + 1.0) / 2.0)
}

/// The CIP-214 euclidean score chain (ADR-0256): `1 / (1 + d²)` at the
/// same float32 rounding contract, one spelling for both dispatches.
fn euclidean_score(squared_distance: f64) -> f64 {
    round_f32(1.0 / (1.0 + squared_distance))
}

/// One `Value` list coordinate. `None` when the entry is not a finite
/// number — the candidate-skip half of `vector_operand`'s contract
/// (ADR-0256: scan candidates are never converted to a fresh `Vec<f64>`).
pub(crate) fn value_coord(value: &Value) -> Option<f64> {
    match value {
        Value::Int(x) => Some(*x as f64),
        Value::Float(x) if x.is_finite() => Some(*x),
        _ => None,
    }
}

/// A candidate property's coordinates: a packed `VECTOR` (ADR-0706) or a
/// plain list. `None` skips the candidate, exactly as `vector_operand`
/// does. The one reader both scan shapes score through.
pub(crate) enum CandidateCoords<'a> {
    Vector(&'a VectorCoords),
    List(&'a [Value]),
}

pub(crate) fn value_coords(value: &Value) -> Option<CandidateCoords<'_>> {
    match value {
        Value::Vector { coords, .. } => Some(CandidateCoords::Vector(coords)),
        Value::List(values) => Some(CandidateCoords::List(values)),
        _ => None,
    }
}

impl CandidateCoords<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            CandidateCoords::Vector(coords) => coords.len(),
            CandidateCoords::List(values) => values.len(),
        }
    }

    /// Whether the source holds 2-byte rows — a half-width `VECTOR`
    /// (ADR-0736); a plain list never does. The one decline question the
    /// packed matrix asks of a candidate.
    pub(crate) fn is_half_width(&self) -> bool {
        match self {
            CandidateCoords::Vector(coords) => coords.is_half_width(),
            CandidateCoords::List(_) => false,
        }
    }

    /// The coordinates as one `f64` list — the packed family's own
    /// widening, or the list's fallible `value_coord` walk (the same
    /// skip contract the scan applies). The query side's one conversion.
    pub(crate) fn to_f64_vec(&self) -> Option<Vec<f64>> {
        match self {
            CandidateCoords::Vector(coords) => Some(coords.to_f64_vec()),
            CandidateCoords::List(values) => values.iter().map(value_coord).collect(),
        }
    }

    /// The `i`th coordinate as `f64` — the one uniform fallible read over
    /// both sources: a packed `VECTOR`'s coordinates are finite numbers by
    /// construction (infallible), a plain list's entries take the scan's
    /// own `value_coord` skip contract.
    pub(crate) fn coord_f64(&self, i: usize) -> Option<f64> {
        match self {
            // Bounds-checked: the `Option` signature is honest, never a
            // panic behind it.
            CandidateCoords::Vector(coords) => (i < coords.len()).then(|| coords.coord_f64(i)),
            CandidateCoords::List(values) => values.get(i).and_then(value_coord),
        }
    }

    /// The scan score over either source — the one dispatch, through the
    /// per-source kernel twins.
    pub(crate) fn score(&self, metric: StorableMetric, query: &PreparedQuery<'_>) -> Option<f64> {
        match self {
            CandidateCoords::Vector(coords) => similarity_coords(metric, query, coords),
            CandidateCoords::List(values) => similarity_values(metric, query, values),
        }
    }
}

/// The query's L2 norm — a per-search constant hoisted out of the scan
/// (ADR-0256). Computed by the same unrolled kernel the per-candidate
/// cosine uses, so the norm is bit-consistent within one search.
fn query_norm(query: &[f64]) -> f64 {
    dot_unrolled(query, query).sqrt()
}

/// The per-search query facts, built once (stellar round 2, std-3): the
/// coordinates, their norm, and the all-zero guard travel together as
/// one type, so no caller can pass a bool that contradicts the slice.
/// (The zero guard is the exact `all(|v| *v == 0.0)` — denormal
/// underflow can zero the norm of a nonzero query, so the norm must not
/// derive the guard.)
pub(crate) struct PreparedQuery<'a> {
    coords: &'a [f64],
    norm: f64,
    zero: bool,
}

impl PreparedQuery<'_> {
    pub(crate) fn prepare(query: &[f64]) -> PreparedQuery<'_> {
        PreparedQuery {
            coords: query,
            norm: query_norm(query),
            zero: query.iter().all(|value| *value == 0.0),
        }
    }

    /// The query's coordinates.
    pub(crate) fn coords(&self) -> &[f64] {
        self.coords
    }

    /// Whether the query is all zeros (a zero query has no cosine).
    pub(crate) fn is_zero(&self) -> bool {
        self.zero
    }

    /// The query's dimension: the one spelling of the length every scan's
    /// length guard and the packed rows' dimension derive from (ADR-0705).
    pub(crate) fn dimension(&self) -> usize {
        self.coords.len()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use relate_model::{Coord, VectorCoordKind};

    use super::*;

    /// Sequential single-accumulator reference, the pre-ADR-0256 kernel.
    fn cosine_raw_sequential(a: &[f64], b: &[f64]) -> f64 {
        let mut dot = 0.0;
        let mut na = 0.0;
        let mut nb = 0.0;
        for i in 0..a.len() {
            dot += a[i] * b[i];
            na += a[i] * a[i];
            nb += b[i] * b[i];
        }
        dot / (na.sqrt() * nb.sqrt())
    }

    fn euclidean_squared_sequential(a: &[f64], b: &[f64]) -> f64 {
        a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
    }

    /// Deterministic LCG so the equivalence corpus is fixed across runs and
    /// platforms.
    fn lcg(state: &mut u64) -> f64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 11) as f64 / (1u64 << 53) as f64) - 0.5
    }

    fn value_list(coords: &[f64]) -> Arc<Vec<Value>> {
        Arc::new(coords.iter().map(|&x| Value::Float(x)).collect())
    }

    /// The reader-path oracle's input: `coords` widened by the model's one
    /// widening, as a `Value` coordinate list.
    fn widened_list(coords: &VectorCoords) -> Value {
        Value::List(value_list(&coords.to_f64_vec()))
    }

    /// ADR-0256: the unrolled kernels reorder only the f64 partial sums, so
    /// every float32-rounded score — the CIP-121/CIP-214 user-visible
    /// contract — matches the sequential reference bit-for-bit over a fixed
    /// corpus of random, aligned, tail-carrying, and scale-varied inputs.
    /// The `Value`-list kernels (the scan path) and the `Vec<f64>` kernels
    /// (the reference path) round identically too.
    #[test]
    fn unrolled_kernels_round_identically_to_sequential() {
        let dims = [1, 2, 7, 8, 9, 15, 16, 17, 63, 64, 65, 127, 128, 1536];
        let mut state = 0x5eed_cafe_f00d_bee5u64;
        for &d in &dims {
            for trial in 0..200 {
                let scale = [1e-8, 1e-3, 1.0, 1e3][trial % 4];
                let a: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
                let b: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
                // The scan path: candidate as a Value coordinate list, query
                // facts hoisted per search, compared against the sequential
                // single-accumulator reference with the same rounding chain.
                let b_values = Value::List(value_list(&b));
                let coords = value_coords(&b_values).expect("list coordinates");
                let prepared = PreparedQuery::prepare(&a);
                assert_eq!(
                    coords.score(StorableMetric::Cosine, &prepared),
                    Some(round_f32(
                        (round_f32(cosine_raw_sequential(&a, &b)) + 1.0) / 2.0
                    )),
                    "cosine d={d} trial={trial}"
                );
                assert_eq!(
                    coords.score(StorableMetric::Euclidean, &prepared),
                    Some(round_f32(
                        1.0 / (1.0 + euclidean_squared_sequential(&a, &b))
                    )),
                    "euclidean d={d} trial={trial}"
                );
            }
        }
    }

    /// ADR-0705: a packed f32 row scores bit-identically to the same
    /// coordinates walked as `Value`s, for both metrics, across aligned and
    /// tail-carrying lengths, scales, and an all-zero row.
    #[test]
    fn packed_row_kernels_match_value_kernels_bit_for_bit() {
        let dims = [1, 2, 7, 8, 9, 15, 16, 17, 63, 64, 65, 127, 128, 384, 1536];
        let mut state = 0x0dd_ba11_cafe_f00du64;
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            for &d in &dims {
                for trial in 0..100 {
                    let scale = [1e-8, 1e-3, 1.0, 1e3][trial % 4];
                    let query: Vec<f64> = (0..d).map(|_| lcg(&mut state) * scale).collect();
                    // Candidates are f32-exact, as a FLOAT32 VECTOR stores them.
                    let row: Vec<f32> = if trial == 0 {
                        vec![0.0; d]
                    } else {
                        (0..d).map(|_| (lcg(&mut state) * scale) as f32).collect()
                    };
                    let packed = VectorCoords::from_f32(row.clone());
                    let values = widened_list(&packed);
                    let coords = value_coords(&values).expect("list coordinates");
                    let prepared = PreparedQuery::prepare(&query);
                    let from_values = coords.score(metric, &prepared);
                    let from_row = similarity_row(metric, &prepared, &row);
                    assert_eq!(
                        from_values.map(f64::to_bits),
                        from_row.map(f64::to_bits),
                        "{metric:?} d={d} trial={trial}"
                    );
                    // The `f32`-family value read runs the same slice kernel.
                    assert_eq!(
                        from_values.map(f64::to_bits),
                        similarity_coords(metric, &prepared, &packed).map(f64::to_bits),
                        "packed {metric:?} d={d} trial={trial}"
                    );
                }
            }
        }
        let prepared = PreparedQuery::prepare(&[1.0, 2.0]);
        assert!(
            similarity_row(StorableMetric::Cosine, &prepared, &[1.0]).is_none(),
            "length mismatch skips"
        );
        let zero_query = PreparedQuery::prepare(&[0.0, 0.0]);
        assert!(
            similarity_row(StorableMetric::Cosine, &zero_query, &[1.0, 1.0]).is_none(),
            "zero query skips cosine"
        );
    }

    /// ns-per-coordinate of the reader kernel (the pre-slice scan body) against
    /// the slice kernel over the same packed rows, same machine, same binary,
    /// alternating rounds. Ignored by default: run with
    /// `cargo test --release -p relate-executor --lib kernel_ns_per_coordinate
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing harness, run explicitly in release"]
    fn kernel_ns_per_coordinate() {
        use std::hint::black_box;
        use std::time::Instant;
        for (rows, dim) in [(100_000usize, 384usize), (20_000, 1024)] {
            let mut state = 0x7a11_ed00_5eed_beefu64;
            let data: Vec<f32> = (0..rows * dim).map(|_| lcg(&mut state) as f32).collect();
            let query: Vec<f64> = (0..dim).map(|_| lcg(&mut state)).collect();
            let prepared = PreparedQuery::prepare(&query);
            for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
                let mut best_reader = f64::MAX;
                let mut best_slice = f64::MAX;
                for _round in 0..7 {
                    let start = Instant::now();
                    let mut acc = 0.0;
                    for row in data.chunks_exact(dim) {
                        acc += similarity(metric, &prepared, dim, |i| Some(f64::from(row[i])))
                            .unwrap_or(0.0);
                    }
                    black_box(acc);
                    best_reader = best_reader.min(start.elapsed().as_secs_f64());
                    let start = Instant::now();
                    let mut acc = 0.0;
                    for row in data.chunks_exact(dim) {
                        acc += similarity_row(metric, &prepared, row).unwrap_or(0.0);
                    }
                    black_box(acc);
                    best_slice = best_slice.min(start.elapsed().as_secs_f64());
                }
                let coords = (rows * dim) as f64;
                println!(
                    "{rows}x{dim} {metric:?}: reader {:.3} ns/coord, slice {:.3} ns/coord, slice/reader {:.3}",
                    best_reader * 1e9 / coords,
                    best_slice * 1e9 / coords,
                    best_slice / best_reader
                );
            }
        }
    }

    /// The two-byte families (ADR-0736) and the `f64` and integer families
    /// are not `f32` slices: they widen each coordinate through the reader,
    /// and score exactly as the same widened values do as a `Value` list.
    #[test]
    fn non_f32_families_score_like_their_widened_values() {
        let mut state = 0x16b1_7f10_a7be_5eedu64;
        let query: Vec<f64> = (0..37).map(|_| lcg(&mut state)).collect();
        let prepared = PreparedQuery::prepare(&query);
        // Exactly-representable samples, packed by the model's own policy.
        let half = |kind| {
            VectorCoords::from_coords(
                kind,
                (0..37).map(|i| Coord::F(f64::from(i % 7) * 0.25 - 0.5)),
            )
            .expect("finite samples pack")
        };
        let families = [
            half(VectorCoordKind::Float16),
            half(VectorCoordKind::BFloat16),
            VectorCoords::from_f64((0..37).map(|_| lcg(&mut state)).collect::<Vec<_>>()),
            VectorCoords::from_int((0..37).map(|i| i64::from(i % 5) + 1).collect::<Vec<_>>()),
        ];
        for coords in &families {
            assert!(coords.as_f32().is_none());
            let values = widened_list(coords);
            let reader_coords = value_coords(&values).expect("list coordinates");
            for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
                let reader = reader_coords.score(metric, &prepared);
                assert_eq!(
                    reader.map(f64::to_bits),
                    similarity_coords(metric, &prepared, coords).map(f64::to_bits),
                    "{metric:?}"
                );
            }
        }
    }

    /// The slice kernel keeps the zero skip on the edge rows (all-zero, a lone
    /// `f32` denormal, the largest finite `f32`) exactly as the reader kernel
    /// reports them, bit for bit.
    #[test]
    fn slice_kernel_edge_rows_match_the_reader_kernel() {
        let query = PreparedQuery::prepare(&[1.0, 1.0, 1.0]);
        for row in [
            [0.0f32, 0.0, 0.0],
            [f32::from_bits(1), 0.0, 0.0],
            [f32::MAX, 0.0, 0.0],
            [-1.5, 2.5, -0.0],
        ] {
            let widened: Vec<f64> = row.iter().map(|&c| f64::from(c)).collect();
            let values = Value::List(value_list(&widened));
            for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
                let reader = value_coords(&values)
                    .expect("list coordinates")
                    .score(metric, &query);
                assert_eq!(
                    reader.map(f64::to_bits),
                    similarity_row(metric, &query, &row).map(f64::to_bits),
                    "{metric:?} {row:?}"
                );
            }
        }
    }

    /// The kernels keep `vector_operand`'s skip contracts: a non-number or
    /// non-finite coordinate, a non-list property, and an all-zero cosine
    /// candidate all skip the candidate (None); euclidean has no zero
    /// guard.
    #[test]
    fn value_kernels_keep_the_skip_contracts() {
        let query = [1.0, 0.0];
        let qn = query_norm(&query);
        let values = |coords: &[Value]| Value::List(Arc::new(coords.to_vec()));
        fn value_reader(coords: &[Value; 2]) -> impl Fn(usize) -> Option<f64> + '_ {
            move |i| value_coord(&coords[i])
        }

        // (The query/candidate length check lives in `similarity`.)
        let non_number = [Value::Int(1), Value::Null];
        assert!(
            cosine_lanes(&query, qn, 2, value_reader(&non_number)).is_none(),
            "non-number coordinate"
        );
        let non_finite = [Value::Float(f64::NAN), Value::Float(0.0)];
        assert!(
            cosine_lanes(&query, qn, 2, value_reader(&non_finite)).is_none(),
            "non-finite coordinate"
        );
        let zero = [Value::Float(0.0), Value::Float(0.0)];
        assert!(
            cosine_lanes(&query, qn, 2, value_reader(&zero)).is_none(),
            "zero-vector candidate"
        );
        assert!(
            euclidean_squared_lanes(&query, 2, value_reader(&zero)).is_some(),
            "euclidean has no zero guard"
        );
        assert!(value_coords(&Value::Null).is_none(), "null property");
        assert!(value_coords(&Value::Int(3)).is_none(), "scalar property");
        assert_eq!(
            value_coords(&values(&[Value::Float(1.0)])).map(|c| c.len()),
            Some(1)
        );
    }

    /// ADR-0772: a vector stored under the no-declaration kind is FLOAT16.
    /// When every coordinate is exactly representable in binary16, the stored
    /// value widens back to the same `f64` the FLOAT32 spelling holds, so the
    /// score — and the ranking it orders — is bit-identical. The default costs
    /// no recall on f16-exact embeddings.
    #[test]
    fn the_default_stored_kind_scores_identically_to_float32_when_exact() {
        use relate_model::{Coord, VectorCoordKind, VectorCoords, DEFAULT_STORED_VECTOR_KIND};
        assert_eq!(DEFAULT_STORED_VECTOR_KIND, VectorCoordKind::Float16);
        // Multiples of 1/16 in [-1, 1): exact in both binary16 and binary32.
        let exact = |seed: i64, d: usize| -> Vec<f64> {
            (0..d)
                .map(|i| ((seed + i as i64).rem_euclid(32) as f64 - 16.0) / 16.0)
                .collect()
        };
        let build = |kind, xs: &[f64]| {
            Value::vector(
                kind,
                VectorCoords::from_coords(kind, xs.iter().map(|&x| Coord::F(x)))
                    .expect("exact in both kinds"),
            )
        };
        let query = exact(3, 8);
        let prepared = PreparedQuery::prepare(&query);
        // A per-seed bit-identical score orders every candidate identically, so
        // the score equality is the whole recall-neutral proof.
        for metric in [StorableMetric::Cosine, StorableMetric::Euclidean] {
            for seed in 0..24 {
                let xs = exact(seed, 8);
                let s32 = value_coords(&build(VectorCoordKind::Float32, &xs))
                    .unwrap()
                    .score(metric, &prepared)
                    .unwrap();
                let s16 = value_coords(&build(DEFAULT_STORED_VECTOR_KIND, &xs))
                    .unwrap()
                    .score(metric, &prepared)
                    .unwrap();
                assert_eq!(s32.to_bits(), s16.to_bits(), "{metric:?} seed={seed}");
            }
        }
    }
}
