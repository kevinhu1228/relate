//! The ordered index arm of the start-node candidate funnel (ADR-0853): a
//! range index's postings walked in key order, so an `ORDER BY n.p … LIMIT`
//! window can stop reading once it is full.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use relate_core::{NodeId, Result, Value};
use relate_ir::{rejects_null_property, Expr, NodePattern, PathPattern};

use super::expr_safety::is_bare_node_scan_of;
use super::order_basis::OrderBasis;
use super::pattern_policies::RowFold;
use super::pushdown::flatten_and_owned;
use crate::graph::{Extremum, NodeScanRange, OrderedPostedWalk, WalkStep};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{extract_id_bounds, IdBounds};
use crate::row::Row;

/// The walk that serves `np` in `basis` order, when every fact the arm needs
/// holds — and `None` for a clause that runs exactly as before:
///
/// - the basis is a property basis over `np`'s own variable, unbound in
///   `row`, and `np` is one static label with no inline map or `WHERE`;
/// - the view sees the committed base alone ([`ExecGraph::sees_exact_base_stats`]:
///   the range index's completeness is a statement about the latest
///   committed state, so a view with its own writes or a pinned older
///   snapshot scans);
/// - a RANGE index on `(label, key)` answers in `ORDER BY` order (complete
///   order map, both ends the same `Int` or `String` key variant);
/// - some conjunct of the clause's `WHERE` rejects a null `n.key`, so the
///   nodes the index never posts (no value) cannot have been answers.
pub(crate) fn ordered_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    basis: &OrderBasis,
) -> Option<OrderedPostedWalk> {
    with_ordered_target(graph, np, row, conjuncts, basis, |label, key, direction| {
        graph
            .base()
            .ordered_posted_walk_at(label, key, direction, graph.snapshot_ts())
    })
}

/// Whether [`ordered_arm`] would serve the clause — the same decision, asked
/// without building the walk.
fn serves_ordered(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    basis: &OrderBasis,
) -> bool {
    with_ordered_target(graph, np, row, conjuncts, basis, |label, key, _| {
        graph.base().ordered_posted_pair(label, key)
    })
    .is_some()
}

/// The one eligibility test of the ordered arm: every fact [`ordered_arm`]
/// lists, then `serve` over the `(label, key, direction)` the index would be
/// read at.
fn with_ordered_target<R>(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    basis: &OrderBasis,
    serve: impl FnOnce(&str, &str, Extremum) -> Option<R>,
) -> Option<R> {
    let OrderBasis::Property {
        var,
        key,
        direction,
    } = basis
    else {
        return None;
    };
    let ([(label, _)], true, None, None) = (
        np.labels.as_slice(),
        np.labels_serve_by_name(),
        np.properties.as_ref(),
        np.where_clause.as_ref(),
    ) else {
        return None;
    };
    if np.variable.as_ref() != Some(var) || row.get_name(var).is_some() {
        return None;
    }
    if !conjuncts
        .iter()
        .any(|conjunct| rejects_null_property(conjunct, var, key))
    {
        return None;
    }
    if !graph.sees_exact_base_stats() {
        return None;
    }
    label.with_str(|label| key.with_str(|key| serve(label, key, *direction)))
}

/// Chunk size for id-ordered node walks: small enough that `LIMIT 50` stops
/// on its first chunk, large enough to amortize the `IdVec` read lock.
const ID_WALK_CHUNK: usize = 64;

/// Chunked id-ordered node walk over the committed base `IdVec`, ascending or
/// descending, optionally narrowed by [`IdBounds`] (REL8-3014).
pub(crate) struct NodeIdWalk {
    start: usize,
    end: usize,
    bounds: Option<IdBounds>,
    descending: bool,
    overflow_done: bool,
    overflow: Vec<NodeId>,
    overflow_pos: usize,
}

impl NodeIdWalk {
    pub(crate) fn new(span: usize, bounds: Option<IdBounds>, descending: bool) -> Self {
        let range = match bounds {
            Some(b) => b.to_scan_range(span),
            None => NodeScanRange {
                start: 0,
                end: span,
                include_overflow: true,
            },
        };
        Self {
            start: range.start,
            end: range.end,
            bounds,
            descending,
            overflow_done: !range.include_overflow,
            overflow: Vec::new(),
            overflow_pos: 0,
        }
    }

    fn next_chunk(&mut self, graph: &ExecGraph<'_>) -> Result<Option<Vec<NodeId>>> {
        if self.descending && !self.overflow_done {
            if let Some(chunk) = self.next_overflow_chunk(graph)? {
                return Ok(Some(chunk));
            }
        }
        if self.start < self.end {
            let mut out = Vec::with_capacity(ID_WALK_CHUNK);
            let range = NodeScanRange {
                start: self.start,
                end: self.end,
                include_overflow: false,
            };
            graph.for_each_node_chunk_in_range_ordered(
                range,
                ID_WALK_CHUNK,
                None,
                self.descending,
                |chunk| {
                    out.extend_from_slice(chunk);
                    Ok(ControlFlow::Break(()))
                },
            )?;
            let last_idx = out
                .last()
                .map(|&last| usize::try_from(last).expect("dense node id slot is non-negative"));
            if self.descending {
                self.end = last_idx.unwrap_or(self.start);
            } else {
                self.start = last_idx.map_or(self.end, |idx| idx.saturating_add(1).min(self.end));
            }
            if !out.is_empty() {
                crate::ctx::count_node_reads(out.len() as u64);
                return Ok(Some(out));
            }
        }
        if !self.descending && !self.overflow_done {
            if let Some(chunk) = self.next_overflow_chunk(graph)? {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }

    /// Advance the dense cursor by `count` slots in O(1) after an exactness-
    /// window `SKIP` jump consumed `count` leading rows.
    pub(crate) fn skip_dense(&mut self, count: usize) {
        let mut range = NodeScanRange {
            start: self.start,
            end: self.end,
            include_overflow: false,
        };
        range.skip_leading(count, self.descending);
        self.start = range.start;
        self.end = range.end;
    }

    fn next_overflow_chunk(&mut self, graph: &ExecGraph<'_>) -> Result<Option<Vec<NodeId>>> {
        if self.overflow_pos == 0 && self.overflow.is_empty() {
            if !graph.base().nodes_have_overflow() {
                self.overflow_done = true;
                return Ok(None);
            }
            let bounds = self.bounds;
            self.overflow = graph
                .collect_node_overflow_ordered(self.descending)
                .into_iter()
                .filter(|&id| bounds.is_none_or(|b| b.contains(id)))
                .collect();
            if self.overflow.is_empty() {
                self.overflow_done = true;
                return Ok(None);
            }
        }
        if self.overflow_pos >= self.overflow.len() {
            self.overflow_done = true;
            return Ok(None);
        }
        let next_end = (self.overflow_pos + ID_WALK_CHUNK).min(self.overflow.len());
        let chunk = self.overflow[self.overflow_pos..next_end].to_vec();
        self.overflow_pos = next_end;
        if self.overflow_pos >= self.overflow.len() {
            self.overflow_done = true;
        }
        crate::ctx::count_node_reads(chunk.len() as u64);
        Ok(Some(chunk))
    }
}

/// Whether `np` is eligible for a dedicated chunked [`NodeIdWalk`] over the
/// committed base `IdVec`: unlabeled, no property map, unbound `var`, and
/// exact base snapshot visibility. Shared by [`ordered_node_id_arm`] and
/// [`is_ordered_node_scan`].
fn id_walk_eligible(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    var: &relate_names::SmallName,
) -> bool {
    !np.declares_shape()
        && np.variable.as_ref() == Some(var)
        && row.get_name(var).is_none()
        && graph.sees_exact_base_stats()
}

/// Ordered node-id walk for an unlabeled bare node scan under
/// `OrderBasis::Id` (ascending or descending) when the exactness window holds
/// ([`ExecGraph::sees_exact_base_stats`]).
pub(crate) fn ordered_node_id_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<NodeIdWalk> {
    let OrderBasis::Id {
        var,
        direction,
        extra_vars,
    } = basis
    else {
        return None;
    };
    if !extra_vars.is_empty() || !id_walk_eligible(graph, np, row, var) {
        return None;
    }
    let bounds = extract_id_bounds(var, conjuncts, np.where_clause.as_ref(), graph, row, params);
    let descending = matches!(direction, Extremum::Max);
    Some(NodeIdWalk::new(
        graph.base().node_scan_span(),
        bounds,
        descending,
    ))
}

/// Where the start-node loop's candidates come from (ADR-0853): an id list
/// the clause's own funnel produced, a range index read in key order, or an
/// id-ordered chunked node walk.
pub(crate) enum StartSource {
    /// The forced, seeked or scanned candidates, handed out as one chunk.
    Ids(Vec<NodeId>),
    /// A range index's postings, one bucket per chunk.
    Walk(OrderedPostedWalk),
    /// A chunked ascending or descending node-id walk over the base `IdVec`.
    NodeIdWalk(NodeIdWalk),
}

impl StartSource {
    /// The next chunk of candidates, or `None` once the source is spent.
    /// A walk's bucket is copied out under the index's guard and released
    /// before any node read, so a full window can end the loop at a bucket
    /// boundary, where every later key is strictly worse.
    pub(crate) fn next_chunk(&mut self, graph: &ExecGraph<'_>) -> Result<Option<Vec<NodeId>>> {
        match self {
            StartSource::Ids(ids) if ids.is_empty() => Ok(None),
            StartSource::Ids(ids) => Ok(Some(std::mem::take(ids))),
            StartSource::Walk(walk) => match graph.base().next_ordered_bucket_at(walk) {
                WalkStep::Bucket(bucket) => {
                    crate::ctx::count_node_reads(bucket.len() as u64);
                    Ok(Some(bucket))
                }
                WalkStep::Exhausted => Ok(None),
                WalkStep::Gone => Err(relate_core::Error::internal(
                    "the range index an ordered walk was reading no longer exists",
                )),
            },
            StartSource::NodeIdWalk(walk) => walk.next_chunk(graph),
        }
    }
}

/// Whether the clause is one node scan over one input row that `fold`
/// consumes as a top-k window ordered by the scan's own order: the shape
/// whose answer is the first `keep` rows of that order — an id-ordered
/// scan, or a range index walked in key order that will serve it
/// ([`ordered_arm`] owns when). [`is_bare_node_scan_of`] owns what a scan
/// the walker may stop is.
pub(crate) fn is_ordered_node_scan(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    fold: &dyn RowFold,
) -> bool {
    let ([row], false, [path]) = (rows, optional, patterns) else {
        return false;
    };
    let (Some(node), Some(basis)) = (path.nodes.first(), fold.window_basis()) else {
        return false;
    };
    if !is_bare_node_scan_of(patterns, where_clause, basis.var(), params) {
        return false;
    }
    match basis {
        OrderBasis::Id {
            direction: Extremum::Min,
            extra_vars,
            ..
        } => extra_vars.is_empty(),
        OrderBasis::Id {
            var,
            direction: Extremum::Max,
            extra_vars,
        } => extra_vars.is_empty() && id_walk_eligible(graph, node, row, &var),
        OrderBasis::Property { .. } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            serves_ordered(graph, node, row, &conjuncts, &basis)
        }
    }
}
