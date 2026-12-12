//! The declared indexes' seek family: the shared drain-scan-intersect-recheck
//! driver ([`Graph::lookup_indexed`]), the text, range and spatial seeks over
//! it, the posting-length cardinalities the planner prices them with, and the
//! streaming range-arm count. The pair wiring (build, drain, drop) these read
//! stays in the parent.

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, Result, Value};
use relate_ir::BinaryOp;

use super::index_lookup::RecheckSpec;
use super::index_postings::EqualityRoute;
use super::order::{self, SpatialSeek, StringIndex, StringSeek};
use super::{intersect_acc, point, text, DrainState};
use crate::graph::range_seek::cmp_holds;
use crate::graph::*;
use crate::tiered_set::{id_word, TieredWordSet, WordHash};

impl Graph {
    /// The shared seek: drain each indexed label's pair, scan it, intersect
    /// across labels, and re-check the snapshot. `scan` returns `None` to
    /// decline (the caller scans), as does a pair that vanished between
    /// `indexed_labels` and here — a concurrent `DROP INDEX` must not be
    /// reported as zero rows.
    fn lookup_indexed<St: DrainState>(
        &self,
        pairs: &CoreMap<(u32, u32), St>,
        labels: &[String],
        key: &str,
        ts: u64,
        scan: impl Fn(&St) -> Option<HashSet<NodeId>>,
        pred: impl Fn(&Value) -> bool,
    ) -> Option<Vec<NodeId>> {
        let (kid, lids) = self.indexed_labels(labels, key, pairs)?;
        let mut acc: Option<HashSet<NodeId>> = None;
        for lid in lids {
            self.drain_pair(pairs, lid, kid);
            let st = pairs.get(&(lid, kid))?;
            let next = scan(&st)?;
            drop(st);
            intersect_acc(&mut acc, next);
        }
        Some(self.finish_ids(acc.into_iter().flatten(), labels, key, ts, pred))
    }

    pub(in crate::graph) fn lookup_text_contains(
        &self,
        labels: &[String],
        key: &str,
        needle: &str,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        let grams = text::query_grams(needle)?;
        self.lookup_indexed(
            &self.indexes.gram_pairs,
            labels,
            key,
            ts,
            |st| Some(text::intersect_grams(st, &grams)),
            |v| v.as_string().is_some_and(|s| s.contains(needle)),
        )
    }

    pub(in crate::graph) fn lookup_text_prefix(
        &self,
        labels: &[String],
        key: &str,
        prefix: &str,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        self.lookup_indexed(
            &self.indexes.range_pairs,
            labels,
            key,
            ts,
            |st| Some(order::prefix_ids(&st.order, prefix)),
            |v| v.as_string().is_some_and(|s| s.starts_with(prefix)),
        )
    }

    pub(crate) fn lookup_range_seek(
        &self,
        labels: &[String],
        key: &str,
        seek: &RangeSeek,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        match seek {
            RangeSeek::Equals(values) => self.lookup_equality_seek(labels, key, values, ts),
            RangeSeek::Cmp { op, bound } => {
                let cmp = ComparisonSeek::new(*op, bound)?;
                self.lookup_indexed(
                    &self.indexes.range_pairs,
                    labels,
                    key,
                    ts,
                    |st| cmp.ids(st),
                    |v| cmp.holds(v),
                )
            }
        }
    }

    /// The `=`/`IN` id seek, one route decision (ADR-0614): the
    /// declared postings (ordered, no lazy build) when a declared pair
    /// covers the key; the lazy equality postings when the values pass
    /// the decline predicate; `None` otherwise — the caller scans.
    /// ADR-0665 A/B (measured warm/cold ordering): a declared pair
    /// always outranks the attached experimental store; behind the
    /// declared arm the store's sorted `(key,row)` side-file preempts a
    /// COLD lazy pair (its build was paid at attach, the postings'
    /// build is paid at first serve) while a warm pair keeps the
    /// engine arm — its probe beats the side-file seek. A decline falls
    /// through to the arm.
    pub(crate) fn lookup_equality_seek(
        &self,
        labels: &[String],
        key: &str,
        values: &EqualityValues,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        let slice = values.as_slice();
        match self.values_equality_route(labels, key, slice) {
            EqualityRoute::Declared => self.lookup_range_values(labels, key, values, ts),
            EqualityRoute::Postings => Some(self.postings_equality_serve(labels, key, values, ts)),
            EqualityRoute::Scan => self.prop_store_equality(labels, key, slice, ts, None),
        }
    }

    fn postings_equality_serve(
        &self,
        labels: &[String],
        key: &str,
        values: &EqualityValues,
        ts: u64,
    ) -> Vec<NodeId> {
        if !self.postings_pair_ready(labels, key) {
            if let Some(ids) = self.prop_store_equality(labels, key, values.as_slice(), ts, None) {
                return ids;
            }
        }
        self.equality_postings_values(labels, key, values, ts)
    }

    /// Upper bound on the ids [`Self::lookup_range_seek`] would collect from
    /// the index, counted from posting lengths. `None` when the index cannot
    /// serve the predicate. A comparison with unbounded temporal postings
    /// declines, matching the id seek. The bound is not snapshot-filtered.
    pub(crate) fn range_seek_cardinality(
        &self,
        labels: &[String],
        key: &str,
        seek: &RangeSeek,
    ) -> Option<usize> {
        match seek {
            RangeSeek::Equals(values) => self.eq_cardinality(labels, key, values),
            RangeSeek::Cmp { op, bound } => {
                let cmp = ComparisonSeek::new(*op, bound)?;
                self.range_pair_cost(labels, key, |st| cmp.count(st))
            }
        }
    }

    /// Work upper bound for one range seek across the indexed labels. `Some(0)`
    /// when any label posts nothing, because the label intersection is empty.
    fn range_pair_cost(
        &self,
        labels: &[String],
        key: &str,
        count: impl Fn(&order::RangeIndex) -> Option<usize>,
    ) -> Option<usize> {
        let (kid, lids) = self.indexed_labels(labels, key, &self.indexes.range_pairs)?;
        let mut cost = 0usize;
        for lid in lids {
            self.drain_pair(&self.indexes.range_pairs, lid, kid);
            let st = self.indexes.range_pairs.get(&(lid, kid))?;
            let n = count(&st)?;
            if n == 0 {
                return Some(0);
            }
            cost = cost.saturating_add(n);
        }
        Some(cost)
    }

    /// The `=`/`IN` cardinality: declared posting lengths only — the
    /// postings route has no count-without-build (ADR-0614 §6), so it
    /// answers `None` exactly as the scan route does and the caller
    /// keeps the eager probe.
    fn eq_cardinality(
        &self,
        labels: &[String],
        key: &str,
        values: &EqualityValues,
    ) -> Option<usize> {
        match self.values_equality_route(labels, key, values.as_slice()) {
            EqualityRoute::Declared => self.range_values_cardinality(labels, key, values),
            EqualityRoute::Postings | EqualityRoute::Scan => None,
        }
    }

    /// True when a declared RANGE index covers `(labels, key)` — the
    /// single-key form of [`Self::range_serves_equality`]'s map form,
    /// the WHERE-form seek's half of the route decision.
    pub(crate) fn range_serves_key(&self, labels: &[String], key: &str) -> bool {
        self.indexed_labels(labels, key, &self.indexes.range_pairs)
            .is_some()
    }

    fn range_values_cardinality(
        &self,
        labels: &[String],
        key: &str,
        values: &EqualityValues,
    ) -> Option<usize> {
        let mut total = 0usize;
        let mut served = false;
        for value in values.indexable_values() {
            let n =
                self.range_pair_cost(labels, key, |st| Some(order::equality_count(st, value)))?;
            served = true;
            total = total.saturating_add(n);
        }
        served.then_some(total)
    }

    fn lookup_range_values(
        &self,
        labels: &[String],
        key: &str,
        values: &EqualityValues,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        let (kid, lids) = self.indexed_labels(labels, key, &self.indexes.range_pairs)?;
        let mut matched = HashSet::new();
        for v in values.indexable_values() {
            let mut acc: Option<HashSet<NodeId>> = None;
            for lid in &lids {
                let ids = self.range_equality_ids(*lid, kid, v)?;
                intersect_acc(&mut acc, ids);
            }
            if let Some(ids) = acc {
                matched.extend(ids);
            }
        }
        Some(self.finish_ids(matched, labels, key, ts, |v| values.matches(v)))
    }

    /// The capped form of the declared equality seek: the matches of
    /// `labels` and `props` among the postings of the shortest-posting
    /// `(label, property)` pair, stopping at `cap + 1` matches. No id set
    /// is built and no posting is read past the stop; each posting read
    /// is one node read, counted as examined. Every candidate is checked
    /// against the snapshot at `ts` with [`Graph::node_matches`], the
    /// predicate the unbounded seek's re-check applies. `None` when a pair
    /// vanished (a concurrent `DROP INDEX`): the caller scans instead.
    pub(in crate::graph) fn range_equality_upto(
        &self,
        labels: &[String],
        props: &BTreeMap<String, Value>,
        ts: u64,
        cap: usize,
    ) -> Option<Vec<NodeId>> {
        let mut best: Option<(usize, u32, u32, &Value)> = None;
        for (key, value) in props {
            if GroupKey::for_property_index(value).is_none() {
                return Some(Vec::new());
            }
            let Some(kid) = self.interner.get_id(key) else {
                return Some(Vec::new());
            };
            for label in labels {
                let Some(lid) = self.interner.get_id(label) else {
                    continue;
                };
                if !self.indexes.range_pairs.contains_key(&(lid, kid)) {
                    continue;
                }
                self.drain_pair(&self.indexes.range_pairs, lid, kid);
                let st = self.indexes.range_pairs.get(&(lid, kid))?;
                let count = order::equality_count(&st, value);
                if best.is_none_or(|(least, ..)| count < least) {
                    best = Some((count, lid, kid, value));
                }
            }
        }
        let (_, lid, kid, value) = best?;
        let st = self.indexes.range_pairs.get(&(lid, kid))?;
        let spec = RecheckSpec {
            labels,
            props,
            ts,
            cap: Some(cap),
        };
        let mut walk = self.recheck_walk(&spec);
        order::equality_each(&st, value, |id| walk.visit(id));
        Some(walk.finish())
    }

    /// The length of [`Self::range_equality_ids`]'s answer, read from the
    /// bucket's own length: the planner's per-row start estimate prices
    /// an equality with it, and building the id set to count it made that
    /// estimate O(bucket) on every input row.
    pub(in crate::graph) fn range_equality_count(
        &self,
        lid: u32,
        kid: u32,
        value: &Value,
    ) -> Option<usize> {
        self.drain_pair(&self.indexes.range_pairs, lid, kid);
        let st = self.indexes.range_pairs.get(&(lid, kid))?;
        Some(order::equality_count(&st, value))
    }

    /// Drain the range pair and read its equality postings. `None` when the
    /// pair vanished (a concurrent `DROP INDEX`), so the caller scans
    /// instead of reporting zero rows.
    pub(in crate::graph) fn range_equality_ids(
        &self,
        lid: u32,
        kid: u32,
        value: &Value,
    ) -> Option<HashSet<NodeId>> {
        self.drain_pair(&self.indexes.range_pairs, lid, kid);
        let st = self.indexes.range_pairs.get(&(lid, kid))?;
        Some(order::equality_ids(&st, value))
    }

    pub(crate) fn lookup_spatial_seek(
        &self,
        labels: &[String],
        key: &str,
        seek: &SpatialSeek,
        ts: u64,
    ) -> Option<Vec<NodeId>> {
        self.lookup_indexed(
            &self.indexes.point_pairs,
            labels,
            key,
            ts,
            |st| Some(point::spatial_ids(st, seek)),
            |v| point::spatial_holds(v, seek),
        )
    }

    /// Candidate count of one spatial window on the POINT index over
    /// `(label, property)` (ADR-0838): the R-tree's own envelope hit set
    /// the funnel's [`Graph::lookup_spatial_seek`] starts from, before the
    /// snapshot and residual re-check — a statistics-grade upper bound,
    /// the way [`Graph::pattern_range_rows`] is. `None` when the pair has
    /// no POINT index.
    pub(crate) fn pattern_spatial_rows(
        &self,
        label: &str,
        property: &str,
        seek: &SpatialSeek,
    ) -> Option<u64> {
        let lid = self.interner.get_id(label)?;
        let kid = self.interner.get_id(property)?;
        if !self.drain_pair(&self.indexes.point_pairs, lid, kid) {
            return None;
        }
        let st = self.indexes.point_pairs.get(&(lid, kid))?;
        Some(point::spatial_count(&st, seek) as u64)
    }

    /// Candidate count of one string start over `(label, property)`
    /// (the plan's index-start narration): `Contains` is the TEXT
    /// index's trigram-intersection size the funnel's
    /// [`Graph::lookup_text_contains`] starts from (an `ENDS WITH` needle
    /// shares it), `Prefix` is the RANGE index's posting window the
    /// funnel's [`Graph::lookup_text_prefix`] reads, else (no RANGE index)
    /// the TEXT index's trigram candidates the funnel falls back to,
    /// the index kind reported beside the count — before the snapshot
    /// and residual re-check, a statistics-grade upper bound. `None` when
    /// the pair has no index of the serving kind, or the needle has no
    /// grams (an empty `CONTAINS`): not zero hits.
    pub(crate) fn pattern_string_rows(
        &self,
        label: &str,
        property: &str,
        seek: &StringSeek,
    ) -> Option<(StringIndex, u64)> {
        let lid = self.interner.get_id(label)?;
        let kid = self.interner.get_id(property)?;
        let text_rows = |needle: &str| {
            let grams = text::query_grams(needle)?;
            if !self.drain_pair(&self.indexes.gram_pairs, lid, kid) {
                return None;
            }
            let st = self.indexes.gram_pairs.get(&(lid, kid))?;
            Some(text::count_grams(&st, &grams) as u64)
        };
        match seek {
            StringSeek::Contains(needle) | StringSeek::EndsWith(needle) => {
                text_rows(needle).map(|rows| (StringIndex::Text, rows))
            }
            // The funnel's order: the RANGE index's ordered postings,
            // else the TEXT index's trigrams.
            StringSeek::Prefix(prefix) => {
                let ranged = self
                    .drain_pair(&self.indexes.range_pairs, lid, kid)
                    .then(|| self.indexes.range_pairs.get(&(lid, kid)))
                    .flatten()
                    .map(|st| order::prefix_count(&st.order, prefix) as u64);
                match ranged {
                    Some(rows) => Some((StringIndex::Range, rows)),
                    None => text_rows(prefix).map(|rows| (StringIndex::Text, rows)),
                }
            }
        }
    }

    /// True when every property has a range index on at least one pattern label.
    pub(in crate::graph) fn range_serves_equality(
        &self,
        labels: &[String],
        props: &BTreeMap<String, Value>,
    ) -> bool {
        if labels.is_empty() || props.is_empty() {
            return false;
        }
        props.keys().all(|k| {
            labels.iter().any(|l| {
                self.string_pair_id(l, k)
                    .is_some_and(|pk| self.indexes.range_pairs.contains_key(&pk))
            })
        })
    }

    /// Resolve the tightest comparison-serving indexed label per arm for
    /// `key`'s comparison; arms carrying an uninterned label match no nodes and
    /// are omitted, and `None` is returned if any remaining arm cannot be
    /// served by a declared range index.
    fn resolve_range_seek_arms(
        &self,
        arms: &[Vec<String>],
        key: &str,
        cmp: &ComparisonSeek<'_>,
    ) -> Option<RangeArms> {
        if arms.is_empty() {
            return None;
        }
        let kid = self.interner.get_id(key)?;
        let mut resolved = Vec::with_capacity(arms.len());
        for labels in arms {
            let Some(all_lids) = self.intern_labels(labels) else {
                continue;
            };
            let mut best: Option<(usize, u32)> = None;
            for &lid in &all_lids {
                if !self.indexes.range_pairs.contains_key(&(lid, kid)) {
                    continue;
                }
                self.drain_pair(&self.indexes.range_pairs, lid, kid);
                let st = self.indexes.range_pairs.get(&(lid, kid))?;
                let Some(est) = cmp.count(&st) else {
                    continue;
                };
                if best.is_none_or(|(least, _)| est < least) {
                    best = Some((est, lid));
                }
            }
            let (_, best_lid) = best?;
            resolved.push(RangeArm {
                best_lid,
                labels: all_lids,
            });
        }
        Some(RangeArms {
            kid,
            arms: resolved,
        })
    }

    /// Count distinct live nodes at `ts` matching at least one label conjunction
    /// arm in `arms` whose `key` property satisfies a comparison `seek`,
    /// streaming directly over declared range index postings without
    /// materializing candidate vectors or rows. Returns `Ok(None)` if `seek` is
    /// not a comparison or any arm cannot be served by a declared range index.
    pub(crate) fn count_range_seek_arms(
        &self,
        arms: &[Vec<String>],
        key: &str,
        seek: &RangeSeek,
        ts: u64,
        on_tick: impl FnMut() -> Result<()>,
    ) -> Result<Option<usize>> {
        let Some(cmp) = ComparisonSeek::from_seek(seek) else {
            return Ok(None);
        };
        let Some(resolved) = self.resolve_range_seek_arms(arms, key, &cmp) else {
            return Ok(None);
        };
        let mut examined = 0u64;
        let result = self.stream_range_arms(resolved, &cmp, ts, &mut examined, on_tick);
        crate::ctx::count_node_reads(examined);
        result
    }

    fn stream_range_arms(
        &self,
        RangeArms { kid, arms }: RangeArms,
        cmp: &ComparisonSeek<'_>,
        ts: u64,
        examined: &mut u64,
        mut on_tick: impl FnMut() -> Result<()>,
    ) -> Result<Option<usize>> {
        let mut seen = TieredWordSet::new(WordHash::Id);
        let pred = |v: &Value| cmp.holds(v);
        for arm in arms {
            let Some(st) = self.indexes.range_pairs.get(&(arm.best_lid, kid)) else {
                return Ok(None);
            };
            let Some(step) = cmp.each(&st, |id| {
                *examined += 1;
                on_tick()?;
                if self.raw_node_matches(id, &arm.labels, kid, ts, &pred) {
                    seen.insert(id_word(id), "count")?;
                }
                Ok(())
            }) else {
                return Ok(None);
            };
            step?;
        }
        Ok(Some(seen.len()))
    }
}

/// Validated range-comparison seek view.
///
/// Constructed only via [`Self::new`] / [`Self::from_seek`], which guarantee
/// `order::order_key(bound).is_some()`. Every per-pair read (`ids`, `count`,
/// `each`) gates on `RangeIndex::serves_comparison()`, returning `None` when a
/// pair carries unbounded temporal postings.
struct ComparisonSeek<'a> {
    op: crate::eval::OrderingOperator,
    bin: BinaryOp,
    bound: &'a Value,
}

impl<'a> ComparisonSeek<'a> {
    fn new(op: crate::eval::OrderingOperator, bound: &'a Value) -> Option<Self> {
        order::order_key(bound)?;
        Some(Self {
            op,
            bin: op.binary_op(),
            bound,
        })
    }

    fn from_seek(seek: &'a RangeSeek) -> Option<Self> {
        let RangeSeek::Cmp { op, bound } = seek else {
            return None;
        };
        Self::new(*op, bound)
    }

    fn ids(&self, st: &order::RangeIndex) -> Option<HashSet<NodeId>> {
        st.serves_comparison()
            .then(|| order::range_ids(&st.order, self.bin, self.bound))
    }

    fn count(&self, st: &order::RangeIndex) -> Option<usize> {
        st.serves_comparison()
            .then(|| order::range_count(&st.order, self.bin, self.bound))
    }

    fn each(
        &self,
        st: &order::RangeIndex,
        visit: impl FnMut(NodeId) -> Result<()>,
    ) -> Option<Result<()>> {
        st.serves_comparison()
            .then(|| order::try_each_range_id(&st.order, self.bin, self.bound, visit))
    }

    fn holds(&self, v: &Value) -> bool {
        cmp_holds(v, self.op, self.bound)
    }
}

struct RangeArms {
    kid: u32,
    arms: Vec<RangeArm>,
}

struct RangeArm {
    best_lid: u32,
    labels: Vec<u32>,
}
