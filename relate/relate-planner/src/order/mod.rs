//! Cardinality estimates and MATCH pattern order.
//!
//! A missing count falls back to a rank sentinel. Measured counts may be
//! scaled by relationship degree; rank sentinels stay unscaled.

use std::cmp::Reverse;
use std::collections::HashSet;

use relate_ir::{Direction, Expr, NodePattern, PathPattern, RelPattern};
use relate_names::NamedToken;

use crate::stats::{DegreeDir, DirectionalDegreeStats, PatternStats, TwoHopShape};

#[cfg(test)]
mod degree_stats_tests;
mod estimate;
#[cfg(test)]
mod estimator_matrix_tests;
mod junction;
mod reverse;
mod selectivity;
mod strategy;
#[cfg(test)]
mod strategy_tests;
mod walk_cost;
mod wcoj;
mod wcoj_cost;
#[cfg(test)]
mod wcoj_tests;

pub use estimate::{
    best_seek, crossover_scan_rows, endpoint_estimate, plain_limit_declines_mixed_union,
    plan_value_buckets, range_seek_gated, where_conjuncts_of, Basis, Bound, Estimate, SeekPick,
};
use estimate::{endpoint_bound, RANK_BARE};
pub use junction::{
    can_reverse_varlen_leg, detect_junction_split, junction_legs_have_cross_inline_refs,
    reverse_varlen_leg, split_junction_legs, JunctionSplitPoint,
};
pub use reverse::{can_reverse_path, reverse_path};
use reverse::{
    compact_hops, element_hops, has_reversible_quantified_elements, path_endpoints, reversal_safe,
};
pub use selectivity::SelectivityBucket;
pub use strategy::{
    evaluate_cross_clause_cost, CrossClauseCost, CrossClauseSearchEnd, MatchStrategy,
    HASH_JOIN_MIN_SIDE_ROWS,
};
pub(crate) use strategy::{plan_clause_strategies, plan_match_strategies, ClausePlan};
pub use walk_cost::{apply_degree, apply_hop_bound, apply_path_degree, seed_rows, walk_cost, Hop};
use walk_cost::{scale_rate, score_multi_hop_work, score_output_walk, RelTypes, WalkCost};
pub use wcoj::{
    collect_fused_wcoj_run, plan_wcoj, plan_wcoj_fused, FusedWcojRun, WcojBackEdge, WcojEdgeRef,
    WcojPlan, WcojVertexPlan,
};

/// Total-ordered `f64` wrapper using `f64::total_cmp` for deterministic,
/// panic-free tuple comparisons shared across pattern orientation and WCOJ
/// cost ordering.
#[derive(Clone, Copy, Debug)]
pub(super) struct OrderedF64(pub(super) f64);

impl PartialEq for OrderedF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0).is_eq()
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Direction of a hop traversal as seen from the vertex being expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TraversalDir {
    Out,
    In,
    Both,
}

impl TraversalDir {
    /// Derive the traversal direction from a written `RelPattern` and
    /// `seed_is_start` (from [`seed_on_rel_start`]).
    pub(super) fn from_hop(rel: &RelPattern, seed_is_start: bool) -> Self {
        match rel.direction {
            Direction::Both => Self::Both,
            Direction::Outgoing | Direction::Incoming => {
                if seed_is_start {
                    Self::Out
                } else {
                    Self::In
                }
            }
        }
    }

    /// Convert a `Direction` already oriented away from a bound vertex.
    pub(super) fn from_direction(dir: Direction) -> Self {
        match dir {
            Direction::Outgoing => Self::Out,
            Direction::Incoming => Self::In,
            Direction::Both => Self::Both,
        }
    }

    /// Flip direction when viewing the same edge from its opposite endpoint.
    pub(super) fn flip(self) -> Self {
        match self {
            Self::Out => Self::In,
            Self::In => Self::Out,
            Self::Both => Self::Both,
        }
    }
}

/// Direction-aware hop cardinality and skew summary from
/// [`PatternStats::directional_degree_stats`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HopExtension {
    /// Expected fanout per bound-label row (`edges / label_rows`, or clamped
    /// to `<= 1.0` via [`DirectionalDegreeStats::rate_unique`] when a unique
    /// key applies).
    pub rate: f64,
    /// Estimated output rows for the given input row count.
    pub rows: u128,
    /// Skew / uncertainty ratio `max_degree / avg_degree`, floored at `1.0`.
    pub uncertainty: f64,
    /// Size-biased (second-moment) expected degree `∑ d^2 / edges`.
    pub size_biased_degree: f64,
}

/// Canonical lookup of [`DirectionalDegreeStats`] for a node's label set,
/// single relationship type, and traversal direction. For multiple labels on
/// the node, picks the tightest (minimum-rate) bound, mirroring `label_hits`
/// and `degree_tail`.
pub(super) fn directional_stats_for_labels(
    labels: &[NamedToken],
    rel_type: &NamedToken,
    dir: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<DirectionalDegreeStats> {
    labels
        .iter()
        .filter_map(|label| match dir {
            TraversalDir::Out => stats.directional_degree_stats(label, rel_type, DegreeDir::Out),
            TraversalDir::In => stats.directional_degree_stats(label, rel_type, DegreeDir::In),
            TraversalDir::Both => {
                let out = stats.directional_degree_stats(label, rel_type, DegreeDir::Out)?;
                let inbound = stats.directional_degree_stats(label, rel_type, DegreeDir::In)?;
                Some(DirectionalDegreeStats {
                    edges: out.edges.saturating_add(inbound.edges),
                    label_rows: out.label_rows.max(inbound.label_rows),
                    max_degree: out.max_degree.saturating_add(inbound.max_degree),
                    tail: out.tail.saturating_add(inbound.tail),
                    sum_sq: out.sum_sq.saturating_add(inbound.sum_sq),
                })
            }
        })
        .min_by(|a, b| a.rate().total_cmp(&b.rate()))
}

fn two_hop_for_single_label(
    mid_label: Option<&NamedToken>,
    t1: &NamedToken,
    dir1_at_mid: TraversalDir,
    t2: &NamedToken,
    dir2_at_mid: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<u128> {
    let ask = |shape, a, b| stats.two_hop_count(shape, mid_label, a, b);
    match (dir1_at_mid, dir2_at_mid) {
        // ()-[:t1]->(m)-[:t2]->()
        (TraversalDir::In, TraversalDir::Out) => ask(TwoHopShape::InOut, t1, t2),
        // ()<-[:t1]-(m)<-[:t2]-() == ()-[:t2]->(m)-[:t1]->()
        (TraversalDir::Out, TraversalDir::In) => ask(TwoHopShape::InOut, t2, t1),
        // ()<-[:t1]-(m)-[:t2]->()
        (TraversalDir::Out, TraversalDir::Out) => ask(TwoHopShape::OutOut, t1, t2),
        // ()-[:t1]->(m)<-[:t2]-()
        (TraversalDir::In, TraversalDir::In) => ask(TwoHopShape::InIn, t1, t2),
        (TraversalDir::Both, TraversalDir::Out) => {
            Some(ask(TwoHopShape::InOut, t1, t2)?.saturating_add(ask(TwoHopShape::OutOut, t1, t2)?))
        }
        (TraversalDir::Both, TraversalDir::In) => {
            Some(ask(TwoHopShape::InIn, t1, t2)?.saturating_add(ask(TwoHopShape::InOut, t2, t1)?))
        }
        (TraversalDir::Out, TraversalDir::Both) => {
            Some(ask(TwoHopShape::OutOut, t1, t2)?.saturating_add(ask(TwoHopShape::InOut, t2, t1)?))
        }
        (TraversalDir::In, TraversalDir::Both) => {
            Some(ask(TwoHopShape::InOut, t1, t2)?.saturating_add(ask(TwoHopShape::InIn, t1, t2)?))
        }
        (TraversalDir::Both, TraversalDir::Both) => Some(
            ask(TwoHopShape::InOut, t1, t2)?
                .saturating_add(ask(TwoHopShape::InOut, t2, t1)?)
                .saturating_add(ask(TwoHopShape::OutOut, t1, t2)?)
                .saturating_add(ask(TwoHopShape::InIn, t1, t2)?),
        ),
    }
}

/// Conditional Markov-2 fanout of traversing `(t2, dir2_at_mid)` out of a
/// middle vertex `m` that was reached via `(t1, dir1_at_mid)`, where both
/// directions are oriented as seen from `m`.
///
/// Returns `two_hop_count(shape, mid_label, t1, t2) / edges(m, t1, dir1_at_mid)`,
/// or `None` when the two-hop table or edge denominator is unavailable.
pub(super) fn conditional_two_hop_fanout(
    mid_labels: &[NamedToken],
    t1: &NamedToken,
    dir1_at_mid: TraversalDir,
    t2: &NamedToken,
    dir2_at_mid: TraversalDir,
    stats: &dyn PatternStats,
) -> Option<f64> {
    let thc = if mid_labels.is_empty() {
        two_hop_for_single_label(None, t1, dir1_at_mid, t2, dir2_at_mid, stats)?
    } else {
        mid_labels
            .iter()
            .filter_map(|l| {
                two_hop_for_single_label(Some(l), t1, dir1_at_mid, t2, dir2_at_mid, stats)
            })
            .min()?
    };

    let prev_edges = if !mid_labels.is_empty() {
        directional_stats_for_labels(mid_labels, t1, dir1_at_mid, stats)
            .map(|d| u128::from(d.edges))
    } else {
        None
    }
    .or_else(|| {
        let total = u128::from(stats.rel_type_rows(t1)?);
        Some(match dir1_at_mid {
            TraversalDir::Both => total.saturating_mul(2),
            TraversalDir::Out | TraversalDir::In => total,
        })
    })?;

    if prev_edges == 0 {
        return (thc == 0).then_some(0.0);
    }
    let cond = thc as f64 / prev_edges as f64;
    (cond.is_finite() && cond >= 0.0).then_some(cond)
}

/// Direction-aware hop extension summary (`rate`, scaled `rows`, `uncertainty`,
/// and `size_biased_degree`) when [`PatternStats::directional_degree_stats`]
/// can price the hop. When `unique_key` is `true`, clamps the rate to `<= 1.0`
/// via [`DirectionalDegreeStats::rate_unique`].
pub fn hop_extension(
    rows: u128,
    start: &NodePattern,
    rel: &RelPattern,
    seed_is_start: bool,
    unique_key: bool,
    stats: &dyn PatternStats,
) -> Option<HopExtension> {
    let RelTypes::One(rel_type) = RelTypes::of(rel) else {
        return None;
    };
    let dir = TraversalDir::from_hop(rel, seed_is_start);
    let dstats = directional_stats_for_labels(&start.labels, rel_type, dir, stats)?;
    let rate = if unique_key {
        dstats.rate_unique()
    } else {
        dstats.rate()
    };
    let scaled = scale_rate(rows, rate, Some(dstats.edges));
    Some(HopExtension {
        rate,
        rows: scaled,
        uncertainty: dstats.uncertainty(),
        size_biased_degree: dstats.size_biased_degree(),
    })
}

/// One orientation's price: the degree-scaled walk cost, the seed's own
/// row estimate, the basis that estimate carries, and the peak hop degree
/// skew (`uncertainty >= 1.0`) — the tie-breaks need the seed side and
/// skew, so they are returned rather than recomputed (stellar F-2-6).
#[derive(Clone, Copy)]
struct DirectionCost {
    work: u128,
    walked: u128,
    seed: u128,
    basis: Basis,
    uncertainty: OrderedF64,
}

/// The price of walking `path` in one direction.
fn direction_cost(
    path: &PathPattern,
    reversed: bool,
    bound: Bound<'_>,
    where_conjuncts: &[&Expr],
    stats: &dyn PatternStats,
) -> DirectionCost {
    if path.nodes.is_empty() {
        let Some((first, last)) = has_reversible_quantified_elements(path)
            .then(|| path_endpoints(path))
            .flatten()
        else {
            return DirectionCost {
                work: RANK_BARE,
                walked: RANK_BARE,
                seed: RANK_BARE,
                basis: Basis::Rank,
                uncertainty: OrderedF64(1.0),
            };
        };
        let (seed, dest) = if reversed {
            (last, first)
        } else {
            (first, last)
        };
        let estimate = endpoint_estimate(seed, bound, where_conjuncts.iter().copied(), stats);
        let cost = if path.elements.len() / 2 >= 2 {
            score_multi_hop_work(
                estimate,
                || element_hops(path, reversed),
                endpoint_bound(dest, bound),
                stats,
            )
        } else {
            score_output_walk(estimate, || element_hops(path, reversed), stats)
        };
        return direction_cost_from_walk(estimate, cost);
    }
    let (first, last) = path_endpoints(path).expect("nodes is non-empty");
    let (seed, dest) = if reversed {
        (last, first)
    } else {
        (first, last)
    };
    let estimate = endpoint_estimate(seed, bound, where_conjuncts.iter().copied(), stats);
    let cost = if path.rels.len() >= 2 {
        score_multi_hop_work(
            estimate,
            || compact_hops(path, reversed),
            endpoint_bound(dest, bound),
            stats,
        )
    } else {
        score_output_walk(estimate, || compact_hops(path, reversed), stats)
    };
    direction_cost_from_walk(estimate, cost)
}

fn direction_cost_from_walk(estimate: Estimate, cost: WalkCost) -> DirectionCost {
    DirectionCost {
        work: cost.work,
        walked: cost.walked,
        seed: seed_rows(estimate),
        basis: estimate.basis(),
        uncertainty: cost.uncertainty,
    }
}

/// Which side of `rel` a walk's seed node rides (LABS-426): the typed
/// derivation every walk-orientation consumer shares — a written-outgoing
/// rel seeded from its start side walked forward, a written-incoming one
/// seeded from its start side walked reversed, and an UNDIRECTED rel has
/// no start side in either orientation (the mean stays; the histogram is
/// keyed by the start side only). [`reverse_path`] flips directions, so a
/// post-reversal spelling is its own written direction.
pub fn seed_on_rel_start(rel: &RelPattern, reversed: bool) -> bool {
    match rel.direction {
        relate_ir::Direction::Outgoing => !reversed,
        relate_ir::Direction::Incoming => reversed,
        relate_ir::Direction::Both => false,
    }
}

/// `(reversed, cost)`. A strictly cheaper expanded cost wins. When both
/// directions estimate the same output (a typed hop scaled by its degree),
/// the smaller seed endpoint wins (ADR-0218): that is the scan, and the
/// expanded row count hides it. Equal seeds go to the more trustworthy
/// seed basis; equal bases keep the written direction.
fn choose_orientation(
    path: &PathPattern,
    bound: Bound<'_>,
    where_conjuncts: &[&Expr],
    stats: &dyn PatternStats,
) -> (bool, u128) {
    // The written orientation is the one the elements' left-to-right
    // binding order is defined on; a locked or peer-referenced path keeps
    // it. Beyond that, an orientation is forced exactly when only one
    // endpoint is bound — seed from the bound end.
    let forced = match path_endpoints(path) {
        Some((first, last)) if can_reverse_path(path, bound) => {
            let first_bound = endpoint_bound(first, bound);
            let last_bound = endpoint_bound(last, bound);
            if first_bound && !last_bound {
                Some(false)
            } else if last_bound && !first_bound {
                Some(true)
            } else {
                None
            }
        }
        _ => Some(false),
    };
    if let Some(reversed) = forced {
        return (
            reversed,
            direction_cost(path, reversed, bound, where_conjuncts, stats).walked,
        );
    }
    /// Minimum peak hop-degree uncertainty (`max_degree / avg_degree`) that
    /// triggers opt-in budgeted walk sampling (`RELATE_PLAN_SAMPLE_BUDGET`).
    const UNCERTAINTY_SAMPLE_THRESHOLD: f64 = 10.0;

    let written = direction_cost(path, false, bound, where_conjuncts, stats);
    let flipped = direction_cost(path, true, bound, where_conjuncts, stats);
    let budget = relate_core::resolve_plan_sample_budget();
    if budget > 0
        && (written.uncertainty.0 >= UNCERTAINTY_SAMPLE_THRESHOLD
            || flipped.uncertainty.0 >= UNCERTAINTY_SAMPLE_THRESHOLD)
    {
        if let (Some(w_sample), Some(f_sample)) = (
            stats.sample_walk_work(path, false, where_conjuncts, budget),
            stats.sample_walk_work(path, true, where_conjuncts, budget),
        ) {
            if f_sample != w_sample {
                return if f_sample < w_sample {
                    (true, flipped.walked)
                } else {
                    (false, written.walked)
                };
            }
        }
    }
    // A strictly cheaper cost wins, then the smaller seed; a tie on both
    // goes to the seed whose estimate is the more trustworthy (a
    // statistic over a default table); a tie on basis prefers the less
    // skewed hop distribution (lower uncertainty). Equal everything keeps
    // the written direction.
    let flip = (
        flipped.work,
        flipped.walked,
        flipped.seed,
        Reverse(flipped.basis),
        flipped.uncertainty,
    ) < (
        written.work,
        written.walked,
        written.seed,
        Reverse(written.basis),
        written.uncertainty,
    );
    if flip {
        (true, flipped.walked)
    } else {
        (false, written.walked)
    }
}

fn pattern_touches(path: &PathPattern, bound: Bound<'_>) -> bool {
    relate_ir::path_pattern_vars(path).any(|var| var.with_str(|text| bound(text)))
}

/// Greedy seed plus connected expansion: the cheapest pattern seeds, then
/// each next pattern that shares a variable already bound (LABS-157), or
/// the cheapest remaining one when none is connected. Orientation and the
/// bound set advance with every chosen pattern; the grown set stays
/// internal (connectivity/orientation state — the caller's binding set is
/// `rewrite.rs`'s `advance_bound` fold, the one spelling of what a clause
/// binds). Equal costs keep written order.
pub(crate) fn order_patterns(
    patterns: &mut Vec<PathPattern>,
    prebound: &HashSet<String>,
    where_clause: Option<&Expr>,
    stats: &dyn PatternStats,
) {
    let mut bound = prebound.clone();
    // The MATCH's conjunct view, derived once for every orientation this
    // MATCH prices: the where clause is loop-invariant, so each
    // candidate's `choose_orientation` reads this slice instead of
    // re-flattening the `AND` tree per call.
    let where_conjuncts = where_conjuncts_of(where_clause);
    let mut pending: Vec<(usize, PathPattern)> =
        std::mem::take(patterns).into_iter().enumerate().collect();
    let mut chosen = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        // The bound set stays the loop's mutable state; the ladder reads
        // it through the membership predicate (one view per iteration,
        // re-created after each chosen pattern extends the set).
        let bound_view = |name: &str| bound.contains(name);
        // The greedy candidate rule without the collected index `Vec`s
        // this used to build per iteration: when a pattern is already
        // chosen and some pending pattern connects to the bound set, the
        // connected patterns are the candidates, otherwise every pending
        // pattern is (the first choice is unmade or nothing connects).
        let connected_exists = !chosen.is_empty()
            && pending
                .iter()
                .any(|(_, path)| pattern_touches(path, &bound_view));
        // The first (cost, written) minimum wins — `min_by_key` settles
        // it over the filtered candidates without collecting them.
        let (index, (reversed, _)) = pending
            .iter()
            .enumerate()
            .filter(|(_, (_, path))| !connected_exists || pattern_touches(path, &bound_view))
            .map(|(index, (_, path))| {
                (
                    index,
                    choose_orientation(path, &bound_view, &where_conjuncts, stats),
                )
            })
            .min_by_key(|&(index, (_, cost))| (cost, pending[index].0))
            .expect("candidate set is non-empty");
        let (_, mut path) = pending.remove(index);
        if reversed {
            reverse_path(&mut path);
        }
        add_pattern_vars(&mut bound, &path);
        chosen.push(path);
    }
    *patterns = chosen;
}

/// Add one pattern's variables to a binding set — the ordering pass's own
/// incremental scope, fed pattern by pattern as `order_patterns` commits
/// each chosen orientation. The canonical IR walk supplies the names for
/// both pattern representations.
fn add_pattern_vars(bound: &mut HashSet<String>, p: &PathPattern) {
    // Map-bridge feeds: the bound sets stay String-keyed; every IR name
    // renders once, at its push.
    bound.extend(
        relate_ir::pattern_anchor_variables(p)
            .into_iter()
            .map(|name| name.to_string()),
    );
}

#[cfg(test)]
mod tests;
