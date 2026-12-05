//! Vector-index scan orchestration: the operand, the stored-config read (`stored_config`, the create side's
//! mirror in `super::ddl_options`), and the per-candidate scoring the
//! SEARCH clause machinery (`super::search`) layers over the crate-root
//! similarity kernels ([`crate::vector_similarity`]) and the shared scan
//! contract — the index population, ranked ordering and bounded top-k
//! window — in [`crate::exec::candidates`]. The CIP-240 filter subsystem
//! lives in [`super::search_filters`].

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::SearchIndexSpec;
use relate_model::EntityKind;

use crate::ctx::ExecCtx;
use crate::exec::candidates::{
    enumerated_node_prop, expect_enumerated_candidate, index_population, node_population_ids,
    ranked_candidates, resolve_search_index, TopWindow,
};
use crate::exec::count_vector_scan;
use crate::exec::ddl_options::index_config;
use crate::exec::search_filters::{
    prepare_search_filters, search_filter_passes, PreparedSearchFilter,
};
use crate::metrics::VectorScanCounters;
use crate::overlay::ExecGraph;
use crate::row::Row;
use crate::vector_config::{
    QuantizationType, StorableMetric, StoredVectorConfig, COMPANION_MIN_EXPANSION,
};
use crate::vector_rabitq::{CompanionQuery, Estimate, RowScalars};
use crate::vector_similarity::{similarity_row, value_coords, PreparedQuery};

pub(crate) fn vector_operand(value: &Value) -> Result<Option<Vec<f64>>> {
    // The query side converts once per search (ADR-0256) through the one
    // candidate reader (ADR-0706): a packed VECTOR widens out of its
    // family, a list keeps the per-element read — both with the scan's
    // own skip contract for non-numbers.
    if matches!(value, Value::Null) {
        return Ok(None);
    }
    let Some(coords) = value_coords(value) else {
        return Err(Error::ty(
            "InvalidValueType: vector search requires a numeric list or VECTOR",
        ));
    };
    let values = coords
        .to_f64_vec()
        .ok_or_else(|| Error::ty("InvalidValueType: vector coordinates must be finite numbers"))?;
    if values.is_empty() {
        return Err(Error::ty(
            "InvalidValueType: vector search requires a non-empty vector",
        ));
    }
    Ok(Some(values))
}

/// One drift contract for every invalid stored index option: the
/// create-time validation (`super::ddl_options::create_config`)
/// rejects these shapes on input, so a stored entry that still carries
/// one is catalog drift, never a silently unconfigured index.
fn invalid_index_option(index_name: &str) -> Error {
    Error::execution(format!(
        "InvalidIndexDefinition: vector index {index_name} has an invalid indexConfig option"
    ))
}

/// The stored read of a vector index's options: navigate the outer
/// `indexConfig` (the one [`index_config`] boundary, shared with the
/// create side) and reuse the root schema's stored read
/// ([`crate::vector_config::parse_stored_config`], the one parse plus
/// its legacy fold), mapping any failure onto the drift contract — a
/// stored entry a CREATE would have rejected is catalog drift.
fn stored_config(
    options: &BTreeMap<String, Value>,
    index_name: &str,
) -> Result<StoredVectorConfig> {
    // Absent is the parse over the empty config (the documented
    // defaults), and every failure folds onto the drift contract —
    // through the stored read's parse, whose one legacy fold keeps
    // indexes older builds created queryable.
    let empty = BTreeMap::new();
    let config = index_config(options)
        .map_err(|_| invalid_index_option(index_name))?
        .unwrap_or(&empty);
    crate::vector_config::parse_stored_config(config).map_err(|_| invalid_index_option(index_name))
}

/// The catalog-descriptor phase: fetch the index detail and options,
/// validate the kind and `indexConfig` leaves, and parse the metric and
/// the one indexed property — everything the scan needs before a
/// candidate is ever scored.
pub(crate) fn resolve_vector_index(
    graph: &ExecGraph<'_>,
    index_name: &str,
    query: &[f64],
) -> Result<VectorScan> {
    // The shared SEARCH index resolution (stellar round 3, std-6): the
    // schema read, the missing-index policy, and the wrong-kind
    // rejection are the one spelling in `exec::candidates`, shared with
    // the fulltext path.
    let (detail, options) =
        resolve_search_index(graph, index_name, crate::redo::IndexKindSpec::Vector)?;
    let config = stored_config(&options, index_name)?;
    if config
        .dimension
        .is_some_and(|dimension| dimension != query.len())
    {
        return Err(Error::ty("VectorIndexDimensionalityMismatch"));
    }
    let metric = config.metric;
    // A vector index always indexes exactly one property (catalog DDL
    // invariant) — no fabricated empty property name, and a drifted
    // multi-property detail fails loudly instead of first() quietly
    // picking a winner (stellar round 1, std-5).
    let [property] = detail.properties.as_slice() else {
        return Err(Error::execution(format!(
            "InvalidIndexDefinition: vector index {index_name} must index exactly one property"
        )));
    };
    let property = property.clone();
    // The companion serves a BINARY-quantized index unless the engine switch
    // disables it (the default is on, ADR-0424); its rerank width is the
    // stored expansion factor, floored at [`COMPANION_MIN_EXPANSION`] and
    // ceilinged by the parse's `COMPANION_MAX_EXPANSION` admission (the
    // stored read already rejected an out-of-domain value as catalog drift,
    // so this trusts it). [`companion_eligible`] folds in the test-hooks label
    // allow-list behind its own signature.
    let companion_expansion = (config.quantization == QuantizationType::Binary
        && crate::vector_config::companion_eligible(&detail.labels))
    .then(|| {
        config
            .expansion
            .map_or(COMPANION_MIN_EXPANSION, |f| f.max(COMPANION_MIN_EXPANSION))
    });
    Ok(VectorScan {
        detail,
        property,
        metric,
        companion_expansion,
    })
}

/// The resolved facts one vector scan needs, from the one canonical
/// resolver ([`resolve_vector_index`]): the catalog detail (whose
/// relationship flag is the entity kind's fact — one derivation,
/// [`crate::redo::IndexDetailSpec::entity_kind`] — and whose labels gate
/// the population), the single indexed property, and the stored
/// similarity metric.
pub(crate) struct VectorScan {
    pub(crate) detail: crate::redo::IndexDetailSpec,
    pub(crate) property: String,
    pub(crate) metric: StorableMetric,
    /// The binary companion's rerank-width multiplier, when this search may
    /// use the companion: the index is BINARY-quantized and the engine switch
    /// did not disable it (the default is on, ADR-0424). `None` keeps the
    /// exact paths.
    pub(crate) companion_expansion: Option<f64>,
}

/// The SEARCH clause's vector candidate generation — the fulltext
/// orchestration's twin ([`super::fulltext::index_candidates`]): index
/// resolution, the CIP-240 decomposed predicates prepared against the
/// input row, the similarity scan, survivor materialization. The
/// preparation returns the entity kind with the prepared predicates —
/// the one derivation — and the returned candidates materialize with
/// that kind.
pub(crate) fn index_candidates(
    ctx: ExecCtx<'_>,
    index: &SearchIndexSpec,
    input: &Row,
    query: &[f64],
    window: usize,
) -> Result<(EntityKind, Vec<(Value, f64)>)> {
    let ExecCtx { graph, params, .. } = ctx;
    let scan = resolve_vector_index(graph, &index.index_name, query)?;
    let (kind, prepared) =
        prepare_search_filters(&index.filters, &scan.detail, graph, input, params)?;
    let candidates = scan_candidates(ctx, &scan, query, window, kind, &prepared)?;
    Ok((kind, candidates))
}

/// The bare similarity scan over resolved facts: every live entity the
/// index's population covers, scored per candidate and gated by the
/// prepared filters, the best `limit` survivors materialized through the
/// one ranked composition. The kind is the caller's — the SEARCH
/// orchestration passes the preparation's returned value, a procedure
/// caller the detail's own.
pub(crate) fn scan_candidates(
    ctx: ExecCtx<'_>,
    scan: &VectorScan,
    query: &[f64],
    limit: usize,
    kind: EntityKind,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<Vec<(Value, f64)>> {
    let ExecCtx { graph, .. } = ctx;
    // The per-search query facts (ADR-0256 hoist, stellar round 2 bundle):
    // norm and zero-guard are shared by every candidate's cosine.
    let prepared = PreparedQuery::prepare(query);
    // ADR-0705: the packed matrix answers when it can serve this view
    // exactly; otherwise the `Value` sweep runs unchanged.
    // The serving path is recorded against the clause (PROFILE's vector-scan
    // counters), so the matrix's decline is observable, not inferred.
    let companion = companion_window(graph, scan, &prepared, limit, filters).transpose()?;
    let (top, served) = match companion {
        Some(top) => (
            top,
            VectorScanCounters {
                companion: 1,
                ..VectorScanCounters::default()
            },
        ),
        None => match matrix_window(graph, scan, &prepared, limit, filters).transpose()? {
            Some(top) => (
                top,
                VectorScanCounters {
                    matrix: 1,
                    ..VectorScanCounters::default()
                },
            ),
            None => (
                value_window(graph, scan, &prepared, limit, filters)?,
                VectorScanCounters {
                    value_scan: 1,
                    ..VectorScanCounters::default()
                },
            ),
        },
    };
    count_vector_scan(served);
    // The survivors materialize through the one ranked composition
    // (exec::candidates), with the kind the caller passed.
    Ok(ranked_candidates(graph, kind, top.into_sorted_rows()))
}

/// The `Value` sweep (ADR-0256): the top-k window filled from the index's
/// population — every live entity the index covers, already gated by the
/// population's own per-kind label/type policies — scored per candidate and
/// filter-gated, [`matrix_window`]'s twin over `Value` coordinate lists.
/// Node indexes read one property per id (ADR-0706 decision 3) and only the
/// ≤ limit survivors become entities in `scan_candidates`'s tail; a `WITH`
/// filter reads a node's other properties only for a row the window would
/// keep. Relationship indexes sweep the population's records.
fn value_window(
    graph: &ExecGraph<'_>,
    scan: &VectorScan,
    prepared: &PreparedQuery<'_>,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<TopWindow> {
    let VectorScan {
        detail,
        property,
        metric,
        ..
    } = scan;
    // The one per-candidate scan body: coordinate parse and score of the
    // indexed property the arm fetched; the arms differ only in how they
    // fetch it and in how the filter gate reads the row.
    let score_of =
        |value: Option<&Value>| -> Option<f64> { value_coords(value?)?.score(*metric, prepared) };
    let mut top = TopWindow::vector_window(limit);
    if detail.relationship {
        // Relationship carriers: the base has no per-type postings, so the
        // population is the sweep and each record's properties are in hand.
        for (id, properties) in index_population(graph, detail) {
            if let Some(score) = score_of(properties.get(property)) {
                top.push_if_passes(score, id, || {
                    search_filter_passes(graph, id, &properties, filters)
                })?;
            }
        }
    } else {
        // Node indexes (ADR-0706 decision 3): one single-key read per id,
        // never the per-candidate full-map rebuild; the node's other
        // properties are read only when a filter must see a row the window
        // would keep.
        for id in node_population_ids(graph, detail) {
            let value = enumerated_node_prop(graph, id, property);
            if let Some(score) = score_of(value.as_ref()) {
                top.push_if_passes(score, id, || node_filters_pass(graph, id, filters))?;
            }
        }
    }
    Ok(top)
}

/// The filter gate of an enumerated node: `true` with no filters (no read),
/// otherwise the node's record read once for `search_filter_passes`. The
/// node scan and the matrix scan share it.
fn node_filters_pass(
    graph: &ExecGraph<'_>,
    id: i64,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<bool> {
    if filters.is_empty() {
        return Ok(true);
    }
    let node = expect_enumerated_candidate(graph.node(id), id);
    search_filter_passes(graph, id, &node.properties, filters)
}

/// The exact-view gate both cached serve paths share (ADR-0705, ADR-0424):
/// exactly one label on a node index, and a view with no uncommitted writes
/// of the reader's own. Returns the label whose population both paths serve.
fn single_label_exact_view<'a>(
    graph: &ExecGraph<'_>,
    detail: &'a crate::redo::IndexDetailSpec,
) -> Option<&'a str> {
    let [label] = detail.labels.as_slice() else {
        return None;
    };
    (!detail.relationship && graph.has_no_pending_writes()).then_some(label.as_str())
}

/// The packed-matrix scan (ADR-0705): the same top-k window the `Value`
/// scan fills, from the node index's packed `f32` rows. `None` when the
/// matrix cannot serve this search exactly — a relationship or
/// multi-label index, or a view with uncommitted writes of its own — or
/// declines it ([`crate::graph::Graph::with_vector_matrix`]); the caller
/// then scans `Value`s.
///
/// Filters keep their pre-ranking semantics: a row is scored first, and
/// only a row the window would retain has its properties read and its
/// filters checked, so a row that fails never enters the window and the
/// next-best passing rows fill it — the `Value` scan's answer, without
/// reading the properties of rows that could not place.
fn matrix_window(
    graph: &ExecGraph<'_>,
    scan: &VectorScan,
    prepared: &PreparedQuery<'_>,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Option<Result<TopWindow>> {
    let VectorScan {
        detail,
        property,
        metric,
        ..
    } = scan;
    let label = single_label_exact_view(graph, detail)?;
    let dim = prepared.dimension();
    graph
        .base()
        .with_vector_matrix(label, property, graph.snapshot_ts(), dim, |matrix| {
            let mut top = TopWindow::vector_window(limit);
            for (id, row) in matrix.rows() {
                let Some(score) = similarity_row(*metric, prepared, row) else {
                    continue;
                };
                // The matrix serves this snapshot, so the row's node is
                // visible in it.
                top.push_if_passes(score, id, || node_filters_pass(graph, id, filters))?;
            }
            Ok(top)
        })
}

/// The binary-companion scan (ADR-0424): stage 1 estimates every coded row's
/// score by AND-and-popcount and keeps the best `expansion x limit` by estimate
/// (filters keep their pre-ranking semantics: a row's filters are read only
/// when the window would retain it); stage 2 rescores those survivors, and
/// every carrier the companion could not code, with the exact kernel from
/// the stored coordinates; a closing pass rescores any row whose estimate's
/// upper bound still reaches the exact window's worst score. No returned
/// score is an estimate. `None` when the companion cannot serve this search
/// exactly (it is off for the index, a relationship or multi-label index, a
/// view with uncommitted writes, a zero cosine query, a query it cannot
/// code, or a declined build); the caller then takes the matrix or the
/// `Value` scan.
fn companion_window(
    graph: &ExecGraph<'_>,
    scan: &VectorScan,
    prepared: &PreparedQuery<'_>,
    limit: usize,
    filters: &[PreparedSearchFilter<'_>],
) -> Option<Result<TopWindow>> {
    let VectorScan {
        detail,
        property,
        metric,
        companion_expansion,
    } = scan;
    let expansion = (*companion_expansion)?;
    let label = single_label_exact_view(graph, detail)?;
    if *metric == StorableMetric::Cosine && prepared.is_zero() {
        return None;
    }
    let dim = prepared.dimension();
    graph
        .base()
        .with_vector_companion(label, property, graph.snapshot_ts(), dim, |c| {
            let query =
                CompanionQuery::new(c.rotation(), c.centroid(), prepared.coords(), c.seed())?;
            Some(companion_scan(
                graph, c, &query, scan, prepared, limit, expansion, filters,
            ))
        })
        .flatten()
}

/// The two stages over one served companion; see [`companion_window`].
#[allow(clippy::too_many_arguments)]
fn companion_scan(
    graph: &ExecGraph<'_>,
    companion: &crate::graph::VectorCompanion,
    query: &CompanionQuery,
    scan: &VectorScan,
    prepared: &PreparedQuery<'_>,
    limit: usize,
    expansion: f64,
    filters: &[PreparedSearchFilter<'_>],
) -> Result<TopWindow> {
    let VectorScan {
        property, metric, ..
    } = scan;
    // `LIMIT 0` has no answer rows: no window can fill, and the no-bar
    // closing pass would otherwise rescore the whole population for nothing.
    if limit == 0 {
        return Ok(TopWindow::vector_window(0));
    }
    let estimate = |bits: &[u64], s: &RowScalars| -> Estimate {
        match metric {
            StorableMetric::Cosine => query.cosine(bits, s),
            StorableMetric::Euclidean => query.neg_squared_distance(bits, s),
        }
    };
    // Stage 1: the estimated window — the best `width` by estimate rank, and
    // the largest estimate error seen (the closing pass's separation test).
    let width = companion_width(expansion, limit, companion.len());
    let mut survivors = TopWindow::vector_window(width);
    let mut max_err = 0.0f64;
    for (id, bits, scalars) in companion.rows() {
        let e = estimate(bits, scalars);
        // A non-finite error disables the separation skip below; it never
        // narrows it (the range guards make it unreachable).
        max_err = max_err.max(finite_or_infinity(e.err));
        survivors.push_if_passes(e.rank, id, || node_filters_pass(graph, id, filters))?;
    }
    // The window's worst retained estimate rank before the window is
    // consumed; `None` means the window never filled, so every coded row is
    // a survivor and the closing pass has nothing to add.
    let window_rank = survivors.worst_score();
    // Stage 2: the exact scores of the survivors and of the uncodable carriers.
    let mut reranker = Reranker::new(graph, property, *metric, prepared, filters, limit);
    reranker.rerank_window(survivors)?;
    for id in companion.exact_ids() {
        reranker.rerank(id)?;
    }
    // Stage 3: the rerank guarantee.
    reranker.closing_pass(companion, estimate, window_rank, max_err)?;
    Ok(reranker.into_top())
}

/// The exact-rerank stages of one companion scan: the result window, the
/// bounded set of ids stage 2 already rescored, and the graph facts a rescore
/// needs. Methods name the stages so the scan reads as its three steps, and
/// [`Self::rescore`] keeps the retained set at the stage-2 ids instead of
/// growing it to the population the closing pass may visit (ADR-0555).
struct Reranker<'a, 'g, 'f> {
    graph: &'g ExecGraph<'f>,
    property: &'a str,
    metric: StorableMetric,
    prepared: &'a PreparedQuery<'a>,
    filters: &'a [PreparedSearchFilter<'a>],
    top: TopWindow,
    reranked: std::collections::HashSet<i64>,
}

impl<'a, 'g, 'f> Reranker<'a, 'g, 'f> {
    fn new(
        graph: &'g ExecGraph<'f>,
        property: &'a str,
        metric: StorableMetric,
        prepared: &'a PreparedQuery<'a>,
        filters: &'a [PreparedSearchFilter<'a>],
        limit: usize,
    ) -> Self {
        Self {
            graph,
            property,
            metric,
            prepared,
            filters,
            top: TopWindow::vector_window(limit),
            reranked: std::collections::HashSet::new(),
        }
    }

    /// The exact user score of `id`'s stored vector, if the carrier has one.
    fn exact_score(&self, id: i64) -> Option<f64> {
        let value = enumerated_node_prop(self.graph, id, self.property);
        value
            .as_ref()
            .and_then(value_coords)
            .and_then(|coords| coords.score(self.metric, self.prepared))
    }

    /// Score `id` into the window, recording it so later stages skip it. The
    /// stage-2 path, whose ids are bounded by the rerank width and the
    /// uncodable carriers.
    fn rerank(&mut self, id: i64) -> Result<()> {
        if self.reranked.insert(id) {
            self.rescore(id)?;
        }
        Ok(())
    }

    /// Score `id` into the window without retaining it: the closing pass
    /// visits each coded row at most once, so it needs no visit set and the
    /// retained set stays bounded (ADR-0555).
    fn rescore(&mut self, id: i64) -> Result<()> {
        let Some(score) = self.exact_score(id) else {
            return Ok(());
        };
        let graph = self.graph;
        let filters = self.filters;
        self.top
            .push_if_passes(score, id, || node_filters_pass(graph, id, filters))
    }

    /// Stage 2: the exact scores of the estimated window's survivors.
    fn rerank_window(&mut self, survivors: TopWindow) -> Result<()> {
        for (id, _) in survivors.into_sorted_rows() {
            self.rerank(id)?;
        }
        Ok(())
    }

    /// The exact window's worst user score, mapped to the estimator's rank
    /// unit (the closing pass's bar).
    fn bar(&self) -> Option<f64> {
        self.top.worst_score().map(|s| rank_bar(self.metric, s))
    }

    /// Stage 3, the rerank guarantee: a row outside the survivors can still
    /// belong to the exact top-k while its estimate's upper bound reaches the
    /// window's bar. One more pass rescored every such row, re-reading the bar
    /// after each; a row skipped earlier stays out because the bar only rises
    /// as better exact rows enter, so no skipped row can reach a later bar.
    /// This replaces the former bounded pass, which dropped any row beyond a
    /// second rerank width and so had no guarantee at all (ADR-0424).
    ///
    /// Memory is the window and the stage-2 id set — the per-row estimate is
    /// recomputed here rather than retained (ADR-0555), one popcount pass.
    /// The exact work is one score per qualifying row: bounded in practice by
    /// the estimate's error, and degenerate only when the window cannot
    /// separate the top-k, where the pass rescores the population (the exact
    /// scan) rather than silently missing rows.
    ///
    /// The separation skip: a non-survivor's estimate rank is at most the
    /// window's worst retained rank, so its upper bound is at most that rank
    /// plus the largest error seen. When that sum is below the exact bar no
    /// non-survivor can enter, and the pass — and its second popcount sweep —
    /// is skipped without weakening the guarantee. The bound uses the largest
    /// error seen, so it separates well-separated windows (most wider ones on
    /// real embeddings) and fails on unstructured data, where the pass runs.
    fn closing_pass<F>(
        &mut self,
        companion: &crate::graph::VectorCompanion,
        estimate: F,
        window_rank: Option<f64>,
        max_err: f64,
    ) -> Result<()>
    where
        F: Fn(&[u64], &RowScalars) -> Estimate,
    {
        let separated = match (self.bar(), window_rank) {
            // The window never filled: every coded row was a survivor.
            (Some(_), None) => true,
            (Some(bar), Some(window_rank)) => window_rank + max_err < bar,
            // No exact bar yet: the window can still be filled by any row.
            (None, _) => false,
        };
        if separated {
            return Ok(());
        }
        for (id, bits, scalars) in companion.rows() {
            if self.reranked.contains(&id) {
                continue;
            }
            let upper = estimate_upper(estimate(bits, scalars));
            if self.bar().is_none_or(|bar| upper >= bar) {
                self.rescore(id)?;
            }
        }
        Ok(())
    }

    fn into_top(self) -> TopWindow {
        self.top
    }
}

/// The stage-1 rerank width: `expansion x limit`, at least `limit`, and
/// bounded by `max(population, limit)` — so it never exceeds the coded
/// population when the population can fill the window. The expansion is a
/// validated finite positive value
/// ([`crate::vector_config::COMPANION_MAX_EXPANSION`]); [`TopWindow`] caps
/// its reserved capacity and its heap only ever grows to the population, so
/// an outsized product cannot allocate past the rows.
pub(crate) fn companion_width(expansion: f64, limit: usize, population: usize) -> usize {
    let scaled = (expansion * limit as f64).ceil() as usize;
    scaled.max(limit).min(population.max(limit))
}

/// A value that must be finite for a bound to hold: a non-finite value means
/// "no bound" and is treated as [`f64::INFINITY`], never dropped.
pub(crate) fn finite_or_infinity(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        f64::INFINITY
    }
}

/// The estimator's upper bound on a row's rank, conservative over a non-finite
/// estimate: a `NaN`/`inf` estimate — which the range guards in the quantizer
/// make unreachable — is treated as "could belong" rather than silently
/// dropped by a `NaN >= bar` comparison.
pub(crate) fn estimate_upper(e: Estimate) -> f64 {
    finite_or_infinity(e.rank) + finite_or_infinity(e.err)
}

/// The estimator's ranking unit at which an exact score `score` (the user
/// scores of ADR-0256) sits, with a slack covering the float32 rounding
/// chain: cosine ranks by the raw cosine (`score = (cosine + 1) / 2`),
/// euclidean by the negated squared distance (`score = 1 / (1 + d^2)`).
pub(crate) fn rank_bar(metric: StorableMetric, score: f64) -> f64 {
    const SLACK: f64 = 1e-6;
    match metric {
        StorableMetric::Cosine => 2.0 * score - 1.0 - SLACK,
        StorableMetric::Euclidean => -(1.0 / score - 1.0) * (1.0 + SLACK) - SLACK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::candidates::ranked_better_cmp;

    /// Deterministic LCG: fixed corpus across runs and platforms.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 11
    }

    /// Brute-force reference for the CIP-225 window: full sort by
    /// `ranked_better_cmp`, drop `offset`, keep `limit`.
    fn reference_window(rows: &[(i64, f64)], offset: usize, limit: usize) -> Vec<(i64, f64)> {
        let mut sorted = rows.to_vec();
        sorted.sort_by(|(left_id, left_score), (right_id, right_score)| {
            ranked_better_cmp(*right_score, *right_id, *left_score, *left_id)
        });
        sorted.drain(..offset.min(sorted.len()));
        sorted.truncate(limit);
        sorted
    }

    /// ADR-0256: the bounded `TopWindow` collector produces exactly the rows
    /// the full-collect `reference_window` oracle produces — score
    /// descending, element id ascending on ties — across window sizes,
    /// offsets, ties, and NaN-scored windows.
    #[test]
    fn top_window_matches_full_sort_reference() {
        // One window-sweep spelling for every corpus below (stellar
        // round 3, std-2): push all rows, then assert the bounded
        // collector equals the full-sort oracle across the six window
        // shapes. NaN != NaN under `==`, so the assertion compares
        // score bit patterns — identical to `==` for the finite corpus.
        let sweep = |rows: &[(i64, f64)], label: &str| {
            let as_bits = |window: Vec<(i64, f64)>| -> Vec<(i64, u64)> {
                window
                    .into_iter()
                    .map(|(id, score)| (id, score.to_bits()))
                    .collect()
            };
            for &(offset, limit) in &[(0usize, 10usize), (0, 1), (5, 7), (3, 0), (0, 500), (17, 3)]
            {
                let mut top = TopWindow::new(offset, limit);
                for &(id, score) in rows {
                    top.push(score, id);
                }
                assert_eq!(
                    as_bits(top.into_sorted_rows()),
                    as_bits(reference_window(rows, offset, limit)),
                    "{label} n={} offset={offset} limit={limit}",
                    rows.len()
                );
            }
        };
        let mut state = 0x5eed_cafe_f00d_bee5u64;
        for trial in 0..50 {
            let n = 1 + (lcg(&mut state) % 200) as usize;
            // Repeated scores force the element-id tiebreak. Non-finite
            // scores are reachable in a real scan (stellar round 3,
            // std-5): a nonzero query whose coordinate squares underflow
            // (e.g. `[1e-320, 0.0]`) hoists a zero norm and the cosine
            // divides by it to NaN — the all-zero guard up front does
            // not cover it. NaN ties every finite score in
            // `ranked_better_cmp`, so a mixed finite/NaN corpus has no
            // transitive order (no consistent full-sort oracle); the
            // all-NaN corpus below pins the tie path where the
            // comparator is the pure element-id order.
            let rows: Vec<(i64, f64)> = (0..n as i64)
                .map(|id| {
                    let score = match lcg(&mut state) % 10 {
                        1 => 0.5,
                        2 => 1.0,
                        _ => (lcg(&mut state) % 1000) as f64 / 997.0,
                    };
                    (id, score)
                })
                .collect();
            sweep(&rows, &format!("trial={trial}"));
            // The NaN-scored corpus: every row NaN, so the score tie
            // (`partial_cmp` → `Equal`) leaves the element-id tiebreak
            // as the whole order — one total order the heap and the
            // full-sort oracle share.
            let nan_rows: Vec<(i64, f64)> = (0..n as i64).map(|id| (id, f64::NAN)).collect();
            sweep(&nan_rows, "all-NaN");
        }
    }
}
