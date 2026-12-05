//! Deterministic synthetic vector corpora for the workspace's vector tests
//! and the ignored companion measurement sweep. One kit, so a corpus shape
//! cannot drift between the engine's unit tests, the sweep and the client
//! integration tests. Every generator draws from a seeded `splitmix64`
//! stream, so the rows are identical across runs and platforms.

/// `splitmix64`: the seeded stream every deterministic draw here uses.
pub fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A standard-normal sample from the seeded stream (Box-Muller).
pub fn gaussian(state: &mut u64) -> f64 {
    let mut next = || (splitmix(state) >> 11) as f64 / (1u64 << 53) as f64;
    let (u1, u2) = (next().max(1e-12), next());
    (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
}

/// The coordinate-wise mean of `rows`.
pub fn centroid(rows: &[Vec<f32>]) -> Vec<f32> {
    let dim = rows[0].len();
    let mut sum = vec![0.0f64; dim];
    for row in rows {
        for (s, &v) in sum.iter_mut().zip(row) {
            *s += f64::from(v);
        }
    }
    sum.iter().map(|s| (s / rows.len() as f64) as f32).collect()
}

/// Isotropic Gaussian rows: no neighbour structure (the adversarial shape).
pub fn iso(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut state = seed;
    (0..n)
        .map(|_| (0..dim).map(|_| gaussian(&mut state) as f32).collect())
        .collect()
}

/// Per-coordinate scale and offset, so the rows are anisotropic and the
/// centroid is not at the origin.
pub fn anisotropic(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut state = seed;
    let scales: Vec<f64> = (0..dim)
        .map(|i| 0.1 + 2.0 * ((i * 7919) % 97) as f64 / 97.0)
        .collect();
    let offsets: Vec<f64> = (0..dim).map(|i| ((i * 31) % 11) as f64 - 5.0).collect();
    (0..n)
        .map(|_| {
            (0..dim)
                .map(|i| (offsets[i] + scales[i] * gaussian(&mut state)) as f32)
                .collect()
        })
        .collect()
}

/// `clusters` well-separated centres (`centre_scale` times a Gaussian), every
/// point its cluster's centre plus a rank-scaled Gaussian noise (`noise`
/// times the in-cluster rank), so a query at a centre has a tight
/// neighbourhood and the ranks are close together.
pub fn clustered(
    n: usize,
    dim: usize,
    clusters: usize,
    seed: u64,
    centre_scale: f64,
    noise: f64,
) -> Vec<Vec<f32>> {
    let mut state = seed;
    let centers: Vec<Vec<f64>> = (0..clusters)
        .map(|_| {
            (0..dim)
                .map(|_| centre_scale * gaussian(&mut state))
                .collect()
        })
        .collect();
    (0..n)
        .map(|i| {
            let center = &centers[i % clusters];
            let rank = (i / clusters) as f64;
            (0..dim)
                .map(|d| (center[d] + noise * rank * gaussian(&mut state)) as f32)
                .collect()
        })
        .collect()
}
