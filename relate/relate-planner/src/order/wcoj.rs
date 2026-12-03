//! Cyclic pattern-graph decomposition and greedy vertex ordering for
//! Worst-Case Optimal Join (WCOJ) multi-way CSR `Intersect` (ADR-0749).
//!
//! Shared between `relate-planner` (`MatchStrategy::WcojIntersect` selection
//! and `EXPLAIN`) and `relate-executor` (`exec/join/intersect.rs`) so planning
//! and execution agree on eligibility and variable elimination order.

use std::collections::{HashMap, HashSet, VecDeque};

use relate_ir::{path_pattern_vars, Direction, Expr, PathPattern};
use relate_names::SmallName;

use crate::stats::PatternStats;

use super::estimate::{endpoint_estimate, where_conjuncts_of};
use super::seed_rows;

/// Reference to one relationship pattern inside a `MATCH` clause's `patterns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojEdgeRef {
    pub pat_idx: usize,
    pub rel_idx: usize,
    pub variable: Option<SmallName>,
}

/// One backward edge from an already-bound vertex (`from_level < current`)
/// to the vertex being closed at `current`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojBackEdge {
    pub from_level: usize,
    /// Direction to traverse from the bound vertex (`from_level`) to the closing vertex.
    pub dir_from_bound: Direction,
    pub edge: WcojEdgeRef,
}

/// One vertex in the WCOJ variable elimination order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojVertexPlan {
    pub variable: Option<SmallName>,
    /// All `(pat_idx, node_idx)` occurrences of this vertex across `patterns`.
    pub occurrences: Vec<(usize, usize)>,
    /// Edges connecting already-bound vertices (`< level`) to this vertex.
    pub backward_edges: Vec<WcojBackEdge>,
    /// Self-loop edges where both endpoints are this vertex.
    pub self_loops: Vec<WcojEdgeRef>,
}

/// Planned WCOJ vertex elimination order for a cyclic fixed-length `MATCH` clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WcojPlan {
    pub vertices: Vec<WcojVertexPlan>,
    pub edge_count: usize,
}

struct RawEdge {
    src: usize,
    dst: usize,
    dir: Direction,
    edge: WcojEdgeRef,
}

/// Decompose a `MATCH` clause into a [`WcojPlan`] if it is an eligible connected
/// cyclic fixed-length pattern with at least one vertex closing `>= 2` distinct
/// already-bound neighbors.
pub fn plan_wcoj(
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) -> Option<WcojPlan> {
    if patterns.is_empty() {
        return None;
    }

    let mut pat_vars: HashSet<String> = HashSet::new();
    let mut seen_rel_vars: HashSet<&SmallName> = HashSet::new();

    for p in patterns {
        if p.nodes.len() < 2
            || p.rels.is_empty()
            || p.rels.len() != p.nodes.len() - 1
            || p.is_shortest_path_function
            || p.has_path_name()
            || p.mode.is_some()
            || p.selector.is_some()
            || p.where_clause.is_some()
            || !p.has_compact_alternating_elements()
        {
            return None;
        }
        for n in &p.nodes {
            if !n.has_static_labels() {
                return None;
            }
            if let Some(props) = &n.properties {
                if !matches!(props, Expr::Map(_)) {
                    return None;
                }
            }
        }
        for r in &p.rels {
            if r.var_length
                || r.quantified
                || !r.types_are_complete_filter()
                || r.properties.is_some()
                || r.where_clause.is_some()
                || r.min_hops != 1
                || r.max_hops.is_some_and(|max| max != 1)
            {
                return None;
            }
            if let Some(rv) = &r.variable {
                if !seen_rel_vars.insert(rv) {
                    return None;
                }
            }
        }
        for v in path_pattern_vars(p) {
            if v.with_str(|s| bound.contains(s)) {
                return None;
            }
            pat_vars.insert(v.to_string());
        }
    }

    for p in patterns {
        for n in &p.nodes {
            if let Some(props) = &n.properties {
                if !relate_ir::all_vars_satisfy(props, |v| pat_vars.contains(v)) {
                    return None;
                }
            }
            if let Some(w) = &n.where_clause {
                if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
                    return None;
                }
            }
        }
    }

    if let Some(w) = where_clause {
        if !relate_ir::all_vars_satisfy(w, |v| pat_vars.contains(v)) {
            return None;
        }
    }

    // Build pattern graph (V, E), merging named node occurrences by variable name.
    let mut name_to_vid: HashMap<&SmallName, usize> = HashMap::new();
    let mut vertex_vars: Vec<Option<SmallName>> = Vec::new();
    let mut vertex_occs: Vec<Vec<(usize, usize)>> = Vec::new();
    let mut raw_edges: Vec<RawEdge> = Vec::new();

    for (pat_idx, p) in patterns.iter().enumerate() {
        let mut node_vids: Vec<usize> = Vec::with_capacity(p.nodes.len());
        for (node_idx, n) in p.nodes.iter().enumerate() {
            let vid = if let Some(var) = &n.variable {
                if let Some(&existing) = name_to_vid.get(var) {
                    existing
                } else {
                    let id = vertex_vars.len();
                    name_to_vid.insert(var, id);
                    vertex_vars.push(Some(var.clone()));
                    vertex_occs.push(Vec::new());
                    id
                }
            } else {
                let id = vertex_vars.len();
                vertex_vars.push(None);
                vertex_occs.push(Vec::new());
                id
            };
            vertex_occs[vid].push((pat_idx, node_idx));
            node_vids.push(vid);
        }

        for (rel_idx, r) in p.rels.iter().enumerate() {
            raw_edges.push(RawEdge {
                src: node_vids[rel_idx],
                dst: node_vids[rel_idx + 1],
                dir: r.direction,
                edge: WcojEdgeRef {
                    pat_idx,
                    rel_idx,
                    variable: r.variable.clone(),
                },
            });
        }
    }

    let n_verts = vertex_vars.len();
    if n_verts < 3 || raw_edges.len() < 3 {
        return None;
    }

    // Build undirected adjacency list for connectivity and degree checks.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_verts];
    for e in &raw_edges {
        if e.src != e.dst {
            adj[e.src].push(e.dst);
            adj[e.dst].push(e.src);
        }
    }

    // Require a single connected component.
    if !is_connected(n_verts, &adj) {
        return None;
    }

    // Estimate each vertex's cardinality using its most selective occurrence.
    let conjuncts = where_conjuncts_of(where_clause);
    let unbound = |_: &str| false;
    let vertex_est: Vec<u128> = (0..n_verts)
        .map(|vid| {
            vertex_occs[vid]
                .iter()
                .map(|&(pi, ni)| {
                    let est = endpoint_estimate(
                        &patterns[pi].nodes[ni],
                        &unbound,
                        conjuncts.iter().copied(),
                        stats,
                    );
                    seed_rows(est)
                })
                .min()
                .unwrap_or(u128::MAX)
        })
        .collect();

    // Greedy WCOJ vertex elimination order:
    // 1. Start from the vertex with minimum estimated cardinality (tie-break: higher degree, lower id).
    // 2. At each step, pick the unplaced vertex with the maximum number of backward edges
    //    to already-placed vertices (closing cycles as early as possible), tie-breaking
    //    by smaller estimated cardinality, higher total degree, then lower id.
    let start_vid =
        (0..n_verts).min_by_key(|&v| (vertex_est[v], std::cmp::Reverse(adj[v].len()), v))?;

    let mut order: Vec<usize> = Vec::with_capacity(n_verts);
    let mut level_of: Vec<Option<usize>> = vec![None; n_verts];
    level_of[start_vid] = Some(0);
    order.push(start_vid);

    while order.len() < n_verts {
        let next_vid = (0..n_verts)
            .filter(|&v| level_of[v].is_none())
            .filter_map(|v| {
                let back_count = raw_edges
                    .iter()
                    .filter(|e| {
                        (e.src == v && e.dst != v && level_of[e.dst].is_some())
                            || (e.dst == v && e.src != v && level_of[e.src].is_some())
                    })
                    .count();
                (back_count > 0).then_some((
                    std::cmp::Reverse(back_count),
                    vertex_est[v],
                    std::cmp::Reverse(adj[v].len()),
                    v,
                ))
            })
            .min()
            .map(|(_, _, _, v)| v)?;

        let lvl = order.len();
        level_of[next_vid] = Some(lvl);
        order.push(next_vid);
    }

    // Build WcojVertexPlan per level and check that at least one vertex closes
    // >= 2 distinct already-bound neighbors.
    let mut vertices: Vec<WcojVertexPlan> = order
        .iter()
        .map(|&vid| WcojVertexPlan {
            variable: vertex_vars[vid].clone(),
            occurrences: std::mem::take(&mut vertex_occs[vid]),
            backward_edges: Vec::new(),
            self_loops: Vec::new(),
        })
        .collect();

    for e in &raw_edges {
        let l_src = level_of[e.src]?;
        let l_dst = level_of[e.dst]?;
        if l_src == l_dst {
            vertices[l_src].self_loops.push(e.edge.clone());
        } else if l_src < l_dst {
            vertices[l_dst].backward_edges.push(WcojBackEdge {
                from_level: l_src,
                dir_from_bound: e.dir,
                edge: e.edge.clone(),
            });
        } else {
            vertices[l_src].backward_edges.push(WcojBackEdge {
                from_level: l_dst,
                dir_from_bound: e.dir.flip(),
                edge: e.edge.clone(),
            });
        }
    }

    let has_multi_way_close = vertices.iter().any(|vp| {
        let distinct_neighbors: HashSet<usize> =
            vp.backward_edges.iter().map(|b| b.from_level).collect();
        distinct_neighbors.len() >= 2
    });
    if !has_multi_way_close {
        return None;
    }

    Some(WcojPlan {
        vertices,
        edge_count: raw_edges.len(),
    })
}

fn is_connected(n_verts: usize, adj: &[Vec<usize>]) -> bool {
    let mut visited = vec![false; n_verts];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0);
    let mut seen = 1usize;
    while let Some(u) = queue.pop_front() {
        for &w in &adj[u] {
            if !visited[w] {
                visited[w] = true;
                seen += 1;
                queue.push_back(w);
            }
        }
    }
    seen == n_verts
}
