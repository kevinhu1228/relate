//! The binary companion of a node vector index (ADR-0424): per
//! `(label, property)` pair, the RaBitQ sign bits and scalars of every
//! carrier's vector ([`crate::vector_rabitq`]), a derived cache like the
//! packed matrix (ADR-0705) and never serialized (ADR-0735):
//!
//! - **Built by the first companion search** over the pair, at the reader's
//!   snapshot. The centroid is the mean of a strided sample of the carriers
//!   (at most [`CENTROID_SAMPLE`] rows), so the build is one pass over the
//!   carriers; the rows are then quantized in chunks on scoped worker
//!   threads. The seed is derived from the label, property and dimension, so
//!   two opens of a store quantize identically.
//! - **Kept current incrementally.** The node write hooks dirty-mark a
//!   written carrier with its commit timestamp ([`DirtyWrites`], shared with
//!   the matrix); a reader refreshes only the dirty rows its snapshot can see.
//!   A write quantizes against the fixed centroid.
//! - **Rebuilt on drift.** The companion is marked stale, and rebuilt by the
//!   next reader at the store's head, when the row count has doubled since the
//!   build or the mean correction factor of rows quantized since the build
//!   falls [`DRIFT_FACTOR_MARGIN`] below the build's mean.
//! - **Served only when exact for the reader**, like the matrix: its snapshot
//!   is at or after the build's, every pending write is newer than it, and the
//!   query dimension matches. A carrier that cannot be coded (the zero
//!   vector, a vector equal to the centroid, a non-finite norm) is kept in
//!   an `exact` set the scan scores with the exact kernel; a carrier the
//!   `Value` scan would skip (a non-number, a wrong length) is not a row.
//!
//! Lock order, as the matrix's: the companion lock, then (briefly) the dirty
//! lock.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use relate_core::{NodeId, Value};

use super::access::visible_version;
#[cfg(feature = "test-hooks")]
use super::build_counter::SharedCounter;
use super::vector_dirty::DirtyWrites;
use super::Graph;
use crate::vector_rabitq::{padded_dim, quantize_row, Rotation, RowScalars, Scratch};
use crate::vector_similarity::value_coords;

/// The most carriers the centroid is averaged over.
const CENTROID_SAMPLE: usize = 65_536;
/// Rows gathered and quantized per chunk during a build.
const BUILD_CHUNK: usize = 4096;
/// The mean correction factor of rows quantized since the build may fall this
/// far below the build's mean before the companion rebuilds (a starting value).
const DRIFT_FACTOR_MARGIN: f64 = 0.05;
/// Rows quantized since the build needed before the factor drift is judged.
const DRIFT_MIN_SAMPLES: usize = 256;

#[cfg(feature = "test-hooks")]
static SERVED: SharedCounter = SharedCounter::new();

/// Take the number of vector searches over `label` the companion served, in
/// this process, resetting it: the test seam behind the off-by-default
/// `test-hooks` feature, the companion's twin of the matrix's counter.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn take_vector_companion_serves(label: &str) -> u64 {
    SERVED.take(label)
}

#[cfg(feature = "test-hooks")]
fn note_served(label: &str) {
    SERVED.bump(label);
}

#[cfg(not(feature = "test-hooks"))]
fn note_served(_label: &str) {}

/// One `(label, property)` pair's companion and the writes it has not seen.
#[derive(Debug, Default)]
pub(super) struct VectorCompanionSlot {
    dirty: DirtyWrites,
    companion: RwLock<Option<Companion>>,
}

/// What one carrier contributes to the companion.
enum CarrierRow {
    /// The carrier's coordinates narrowed to `f32`.
    Row(Vec<f32>),
    /// Not a candidate: not visible, no label, no property, the wrong length,
    /// or a coordinate the `Value` scan skips on (a non-number or non-finite
    /// number).
    Skip,
}

/// One quantized row: its sign bits and scalars, or `None` when it cannot be
/// coded (the scan scores it exactly).
type CodedRow = Option<(Vec<u64>, RowScalars)>;

/// The coded rows of one `(label, property)` pair at `built_ts`.
#[derive(Debug)]
pub(crate) struct Companion {
    dim: usize,
    words: usize,
    built_ts: u64,
    seed: u64,
    rot: Rotation,
    centroid: Vec<f32>,
    ids: Vec<NodeId>,
    bits: Vec<u64>,
    scalars: Vec<RowScalars>,
    pos: HashMap<NodeId, usize>,
    /// Carriers that cannot be coded: the scan scores them exactly.
    exact: HashSet<NodeId>,
    build_rows: usize,
    build_factor_mean: f64,
    quantized: usize,
    quantized_factor_sum: f64,
    stale: bool,
}

impl Companion {
    fn new(dim: usize, built_ts: u64, seed: u64, centroid: Vec<f32>) -> Self {
        Self {
            dim,
            words: padded_dim(dim) / 64,
            built_ts,
            seed,
            rot: Rotation::new(dim, seed),
            centroid,
            ids: Vec::new(),
            bits: Vec::new(),
            scalars: Vec::new(),
            pos: HashMap::new(),
            exact: HashSet::new(),
            build_rows: 0,
            build_factor_mean: 0.0,
            quantized: 0,
            quantized_factor_sum: 0.0,
            stale: false,
        }
    }

    pub(crate) fn rotation(&self) -> &Rotation {
        &self.rot
    }

    pub(crate) fn centroid(&self) -> &[f32] {
        &self.centroid
    }

    pub(crate) fn seed(&self) -> u64 {
        self.seed
    }

    /// Every coded row with its node id, in storage order (the scan's ranking
    /// does not depend on it: ties order by id).
    pub(crate) fn rows(&self) -> impl Iterator<Item = (NodeId, &[u64], &RowScalars)> + '_ {
        self.ids
            .iter()
            .copied()
            .zip(self.bits.chunks_exact(self.words))
            .zip(&self.scalars)
            .map(|((id, bits), scalars)| (id, bits, scalars))
    }

    /// The carriers the scan scores exactly because they cannot be coded.
    pub(crate) fn exact_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.exact.iter().copied()
    }

    /// The number of coded rows — the upper bound on the stage-1 rerank width.
    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether this companion can be brought current for a `dim`-length query
    /// read at snapshot `ts`: the dimensions match and it was built at or
    /// before the reader's snapshot.
    fn can_refresh(&self, dim: usize, ts: u64) -> bool {
        self.dim == dim && self.built_ts <= ts
    }

    /// Fold one quantized row's correction factor into the drift statistics.
    fn observe(&mut self, factor: f32) {
        self.quantized += 1;
        self.quantized_factor_sum += f64::from(factor);
        let doubled = self.ids.len() >= self.build_rows.saturating_mul(2).max(DRIFT_MIN_SAMPLES);
        let drifted = self.quantized >= DRIFT_MIN_SAMPLES
            && self.quantized_factor_sum / (self.quantized as f64)
                < self.build_factor_mean - DRIFT_FACTOR_MARGIN;
        if doubled || drifted {
            self.stale = true;
        }
    }

    fn apply(&mut self, id: NodeId, row: CarrierRow, scratch: &mut Scratch) {
        match row {
            CarrierRow::Skip => {
                self.exact.remove(&id);
                self.remove(id);
            }
            CarrierRow::Row(x) => {
                let mut bits = vec![0u64; self.words];
                match quantize_row(&self.rot, &self.centroid, &x, &mut bits, scratch) {
                    Some(scalars) => {
                        self.exact.remove(&id);
                        self.observe(scalars.factor);
                        match self.pos.get(&id) {
                            Some(&at) => {
                                self.bits[at * self.words..(at + 1) * self.words]
                                    .copy_from_slice(&bits);
                                self.scalars[at] = scalars;
                            }
                            None => {
                                self.pos.insert(id, self.ids.len());
                                self.ids.push(id);
                                self.bits.extend_from_slice(&bits);
                                self.scalars.push(scalars);
                            }
                        }
                    }
                    None => {
                        self.remove(id);
                        self.exact.insert(id);
                    }
                }
            }
        }
    }

    /// Swap-remove `id`'s row, keeping the rows dense.
    fn remove(&mut self, id: NodeId) {
        let Some(at) = self.pos.remove(&id) else {
            return;
        };
        let last = self.ids.len() - 1;
        if at != last {
            let moved = self.ids[last];
            self.ids[at] = moved;
            self.bits
                .copy_within(last * self.words..(last + 1) * self.words, at * self.words);
            self.scalars[at] = self.scalars[last];
            self.pos.insert(moved, at);
        }
        self.ids.pop();
        self.scalars.pop();
        self.bits.truncate(last * self.words);
    }
}

/// The seed of a pair's rotation: a hash of the label, the property and the
/// dimension, so it is the same in every process.
fn pair_seed(label: &str, key: &str, dim: usize) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for byte in label
        .bytes()
        .chain([0])
        .chain(key.bytes())
        .chain([0])
        .chain(dim.to_le_bytes())
    {
        h ^= u64::from(byte);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// One carrier's coordinates as the companion reads them.
fn carrier_row(value: &Value, dim: usize) -> CarrierRow {
    let Some(coords) = value_coords(value) else {
        return CarrierRow::Skip;
    };
    if coords.len() != dim {
        return CarrierRow::Skip;
    }
    let mut row = Vec::with_capacity(dim);
    for i in 0..dim {
        // The scan's own coordinate read: a non-number or non-finite entry
        // skips the whole candidate there, so here.
        let Some(c) = coords.coord_f64(i) else {
            return CarrierRow::Skip;
        };
        row.push(c as f32);
    }
    CarrierRow::Row(row)
}

impl Graph {
    /// Record a node write for every vector companion keyed on one of
    /// `labels`. Free when no companion has been built.
    pub(super) fn vector_companion_note_write(&self, labels: &[u32], id: NodeId) {
        if self.indexes.vector_companions.is_empty() {
            return;
        }
        let ts = self.read_ts();
        for entry in self.indexes.vector_companions.iter() {
            if labels.contains(&entry.key().0) {
                entry.value().dirty.note_write(id, ts);
            }
        }
    }

    /// The carrier's contribution at snapshot `ts`.
    fn companion_carrier(&self, id: NodeId, lid: u32, kid: u32, ts: u64, dim: usize) -> CarrierRow {
        let Some(versions) = self.nodes.get(&id) else {
            return CarrierRow::Skip;
        };
        let Some(version) = visible_version(&versions, ts) else {
            return CarrierRow::Skip;
        };
        let live = &version.live;
        if !live.labels.contains(&lid) {
            return CarrierRow::Skip;
        }
        match live.props.get(kid) {
            Some(value) => carrier_row(value, dim),
            None => CarrierRow::Skip,
        }
    }

    /// Build the companion of `(label, key)` at `ts`: the centroid from a
    /// strided sample, then every carrier quantized in chunks on scoped
    /// worker threads. Deterministic: the result is independent of the
    /// thread count.
    fn build_companion(
        &self,
        label: &str,
        key: &str,
        lid: u32,
        kid: u32,
        ts: u64,
        dim: usize,
    ) -> Companion {
        let ids = self.node_ids_with_label_at(label, ts);
        let seed = pair_seed(label, key, dim);
        // The centroid: the mean of a strided sample of the carriers' rows.
        let stride = ids.len().div_ceil(CENTROID_SAMPLE).max(1);
        let mut sum = vec![0.0f64; dim];
        let mut sampled = 0usize;
        for &id in ids.iter().step_by(stride) {
            if let CarrierRow::Row(x) = self.companion_carrier(id, lid, kid, ts, dim) {
                if x.iter().all(|v| v.is_finite()) {
                    for (s, &v) in sum.iter_mut().zip(&x) {
                        *s += f64::from(v);
                    }
                    sampled += 1;
                }
            }
        }
        let centroid: Vec<f32> = if sampled == 0 {
            vec![0.0; dim]
        } else {
            sum.iter().map(|s| (s / sampled as f64) as f32).collect()
        };
        let mut companion = Companion::new(dim, ts, seed, centroid);
        let words = companion.words;
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(8);
        let mut scratch = Scratch::new(padded_dim(dim));
        let mut factor_sum = 0.0f64;
        for chunk in ids.chunks(BUILD_CHUNK) {
            // Gather the chunk's rows sequentially (graph reads), then
            // quantize them in parallel.
            let mut rows: Vec<(NodeId, Vec<f32>)> = Vec::with_capacity(chunk.len());
            for &id in chunk {
                match self.companion_carrier(id, lid, kid, ts, dim) {
                    CarrierRow::Row(x) => rows.push((id, x)),
                    CarrierRow::Skip => {}
                }
            }
            let coded: Vec<CodedRow> = if threads > 1 && rows.len() >= 256 {
                let per = rows.len().div_ceil(threads);
                let rot = &companion.rot;
                let centroid = &companion.centroid;
                let mut parts: Vec<Vec<CodedRow>> = Vec::new();
                std::thread::scope(|scope| {
                    let handles: Vec<_> = rows
                        .chunks(per)
                        .map(|part| {
                            scope.spawn(move || {
                                let mut scratch = Scratch::new(padded_dim(dim));
                                part.iter()
                                    .map(|(_, x)| {
                                        let mut bits = vec![0u64; words];
                                        quantize_row(rot, centroid, x, &mut bits, &mut scratch)
                                            .map(|s| (bits, s))
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .collect();
                    for handle in handles {
                        parts.push(handle.join().expect("companion build worker panicked"));
                    }
                });
                parts.into_iter().flatten().collect()
            } else {
                rows.iter()
                    .map(|(_, x)| {
                        let mut bits = vec![0u64; words];
                        quantize_row(
                            &companion.rot,
                            &companion.centroid,
                            x,
                            &mut bits,
                            &mut scratch,
                        )
                        .map(|s| (bits, s))
                    })
                    .collect()
            };
            for ((id, _), code) in rows.iter().zip(coded) {
                match code {
                    Some((bits, scalars)) => {
                        factor_sum += f64::from(scalars.factor);
                        companion.pos.insert(*id, companion.ids.len());
                        companion.ids.push(*id);
                        companion.bits.extend_from_slice(&bits);
                        companion.scalars.push(scalars);
                    }
                    None => {
                        companion.exact.insert(*id);
                    }
                }
            }
        }
        companion.build_rows = companion.ids.len();
        companion.build_factor_mean = if companion.ids.is_empty() {
            0.0
        } else {
            factor_sum / companion.ids.len() as f64
        };
        companion
    }

    /// Run `scan` over the companion of `(label, key)` as a reader at
    /// snapshot `ts` with a `dim`-length query sees it, building or
    /// refreshing it first when needed; `None` when it cannot serve this
    /// reader exactly (the caller then takes the matrix or the `Value` scan).
    /// The caller guarantees `ts` is a committed snapshot with no uncommitted
    /// writes of its own. The build or refresh holds the write lock for the
    /// mutation only; the scan runs under the read lock, re-checked.
    pub(crate) fn with_vector_companion<R>(
        &self,
        label: &str,
        key: &str,
        ts: u64,
        dim: usize,
        scan: impl FnOnce(&Companion) -> R,
    ) -> Option<R> {
        let lid = self.label_id(label)?;
        let kid = self.prop_key_id(key)?;
        // Register the slot before any build reads the graph, so a write that
        // lands during the build is recorded as dirty.
        let slot: Arc<VectorCompanionSlot> = Arc::clone(
            &self
                .indexes
                .vector_companions
                .entry((lid, kid))
                .or_default(),
        );
        let serves =
            |c: &Companion| c.can_refresh(dim, ts) && !c.stale && !slot.dirty.has_pending_at(ts);
        {
            let guard = slot
                .companion
                .read()
                .expect("vector companion lock poisoned");
            if let Some(c) = guard.as_ref() {
                if serves(c) {
                    note_served(label);
                    return Some(scan(c));
                }
            }
        }
        {
            let mut guard = slot
                .companion
                .write()
                .expect("vector companion lock poisoned");
            let rebuild = match guard.as_ref() {
                None => true,
                Some(c) if !c.can_refresh(dim, ts) => return None,
                Some(c) => c.stale,
            };
            if rebuild {
                // A build at `ts` is only exact when `ts` covers every write
                // whose hook could have run (see the matrix's first build).
                if self.read_ts() > ts {
                    return None;
                }
                let built = self.build_companion(label, key, lid, kid, ts, dim);
                slot.dirty.take_pending_at(ts);
                *guard = Some(built);
            } else if let Some(c) = guard.as_mut() {
                let mut scratch = Scratch::new(padded_dim(dim));
                for id in slot.dirty.take_pending_at(ts) {
                    let row = self.companion_carrier(id, lid, kid, ts, dim);
                    c.apply(id, row, &mut scratch);
                }
                c.built_ts = ts;
            }
        }
        let guard = slot
            .companion
            .read()
            .expect("vector companion lock poisoned");
        let c = guard.as_ref()?;
        if !serves(c) {
            return None;
        }
        note_served(label);
        Some(scan(c))
    }
}

#[cfg(test)]
mod tests {
    use relate_model::{VectorCoordKind, VectorCoords};

    use super::*;

    /// The two-byte families (ADR-0736) are candidates like any other: the
    /// companion reads them through the scan's own widening read, so a
    /// FLOAT16 and a BFLOAT16 vector code from the `f32` values they hold,
    /// and a wrong-length vector is not a row.
    #[test]
    fn half_width_vectors_are_read_through_the_widening_read() {
        // binary16 patterns of 1.0, -2.0 and 0.5.
        let f16 = Value::vector(
            VectorCoordKind::Float16,
            VectorCoords::from_f16_bits(vec![0x3c00u16, 0xc000, 0x3800]),
        );
        // bfloat16 patterns of 1.0, -2.0 and 0.5.
        let bf16 = Value::vector(
            VectorCoordKind::BFloat16,
            VectorCoords::from_bf16_bits(vec![0x3f80u16, 0xc000, 0x3f00]),
        );
        for value in [f16, bf16] {
            match carrier_row(&value, 3) {
                CarrierRow::Row(row) => assert_eq!(row, vec![1.0, -2.0, 0.5]),
                CarrierRow::Skip => panic!("a half-width vector of the right length is a row"),
            }
            assert!(matches!(carrier_row(&value, 4), CarrierRow::Skip));
        }
    }
}
