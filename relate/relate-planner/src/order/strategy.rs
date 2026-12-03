//! Cost-based physical `MatchStrategy` selection for `MATCH` clauses (ADR-0737).
//!
//! Runs in `relate-planner` after `MATCH` rewrites and pattern ordering, using
//! `PatternStats` to choose between composable physical operators:
//! - `HashJoinJunctionSplit` vs `FrontierNfa` on mixed fixed+varlen patterns,
//! - `HashJoinCrossClause` vs `MorselPipeline` across `MATCH ... WITH ... MATCH`,
//! - `HashJoinTwoPattern` vs `MorselPipeline`/`Walker` on two-pattern joins,
//! - `MorselPipeline` / `FrontierNfa` / `Walker` on remaining shapes.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};

use relate_ir::{is_agg_expr, path_pattern_vars, Clause, Expr, MatchMode, PathPattern, Projection};
use relate_names::{NamedToken, SmallName};

use crate::stats::PatternStats;

use super::estimate::{endpoint_estimate, where_conjuncts_of, Basis, Estimate};
use super::junction::junction_split_pays;
use super::wcoj::plan_wcoj;
use super::{
    apply_hop_bound, can_reverse_path, direction_cost, seed_on_rel_start, seed_rows, walk_cost,
};

/// Minimum side-A / incoming row count before a hash join pays for itself.
pub const HASH_JOIN_MIN_SIDE_ROWS: u128 = 128;

/// Unmeasured cost margin gate against guess prices in two-pattern joins.
const HASH_JOIN_GUESS_MARGIN: u128 = 2;

/// Relative cost of one CSR edge traversal + target-node evaluation versus one
/// integer `NodeId` hash-table build entry (`2:1`). With this ratio:
/// - whenever flipping does not reduce graph edge walks (`build_walked >= nested_edges`),
///   `2 * build_walked + row_count > 2 * nested_edges`, so hash join always declines;
/// - whenever flipping cuts edge walks by at least `row_count / 2` (including 1:1 / N:1
///   patterns with a selective filter on the unshared end), hash join pays.
const CROSS_CLAUSE_HOP_COST: u128 = 2;

/// Planner-selected physical execution strategy for one `MATCH` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchStrategy {
    /// Fixed-length single-pattern morsel pipeline or batched scan/expand.
    MorselPipeline,
    /// Frontier NFA breadth-first traversal for variable-length / quantified patterns.
    FrontierNfa,
    /// Two-pattern hash join over shared node variable(s) (`MATCH (a)--(h), (b)--(h)`).
    HashJoinTwoPattern,
    /// Cross-clause hash join with SemiMask SIP across `MATCH ... WITH ... MATCH`.
    HashJoinCrossClause,
    /// Junction-split hash join separating a selective fixed leg from a var-length/QPP leg.
    HashJoinJunctionSplit,
    /// Worst-Case Optimal Join multi-way sorted CSR intersection on cyclic patterns (ADR-0749).
    WcojIntersect,
    /// Per-row pattern walker (OPTIONAL, SEARCH, REPEATABLE ELEMENTS, shortestPath,
    /// multi-pattern cartesian, or complex GPM).
    Walker,
}

impl MatchStrategy {
    /// Canonical display name rendered in `EXPLAIN` plan details.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MorselPipeline => "MorselPipeline",
            Self::FrontierNfa => "FrontierNfa",
            Self::HashJoinTwoPattern => "HashJoinTwoPattern",
            Self::HashJoinCrossClause => "HashJoinCrossClause",
            Self::HashJoinJunctionSplit => "HashJoinJunctionSplit",
            Self::WcojIntersect => "WcojIntersect",
            Self::Walker => "Walker",
        }
    }
}

/// Which endpoint of a cross-clause pattern is cheaper to scan from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossClauseSearchEnd {
    Start,
    End,
}

impl CrossClauseSearchEnd {
    /// Whether the pattern should be reversed to start from the cheaper end.
    pub fn should_reverse(self) -> bool {
        matches!(self, Self::End)
    }
}

/// Result of pricing a cross-clause `MATCH` pattern against nested-loop re-expansion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrossClauseCost {
    pub cheapest_end: CrossClauseSearchEnd,
    pub pays: bool,
}

/// Canonical cost helper for cross-clause HashJoin vs nested-loop expansion.
///
/// Compares scanning and walking `pat` once from its cheapest measured unshared
/// endpoint plus building the hash table over `row_count` carried rows against
/// expanding `pat` per carried row.
pub fn evaluate_cross_clause_cost(
    pat: &PathPattern,
    shared_vars: &[&SmallName],
    where_conjuncts: &[&Expr],
    row_count: u128,
    stats: &dyn PatternStats,
) -> CrossClauseCost {
    if pat.nodes.len() < 2 || pat.rels.len() != pat.nodes.len() - 1 || row_count == 0 {
        return CrossClauseCost {
            cheapest_end: CrossClauseSearchEnd::Start,
            pays: false,
        };
    }

    let per_row = per_row_expand_cost(pat, shared_vars, stats);
    let nested_edges = per_row.saturating_mul(row_count);
    let nested_cost = nested_edges.saturating_mul(CROSS_CLAUSE_HOP_COST);

    let unbound = |_: &str| false;
    let last = pat.nodes.len() - 1;
    let cost0 = direction_cost(pat, false, &unbound, where_conjuncts, stats);
    let cost1 = direction_cost(pat, true, &unbound, where_conjuncts, stats);
    let key_of = |c: super::DirectionCost| (c.walked, c.seed, Reverse(c.basis));

    let can_reverse = can_reverse_path(pat, &unbound);

    let is_shared_0 = pat.nodes[0]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));
    let is_shared_1 = pat.nodes[last]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));

    let best_unshared = [
        (CrossClauseSearchEnd::Start, !is_shared_0, cost0),
        (
            CrossClauseSearchEnd::End,
            can_reverse && !is_shared_1,
            cost1,
        ),
    ]
    .into_iter()
    .filter(|(_, eligible, cost)| *eligible && !matches!(cost.basis, Basis::Rank))
    .min_by_key(|(_, _, cost)| key_of(*cost));

    let cheapest_end = if let Some((end, _, _)) = best_unshared {
        end
    } else if can_reverse && key_of(cost1) < key_of(cost0) {
        CrossClauseSearchEnd::End
    } else {
        CrossClauseSearchEnd::Start
    };

    let pays = best_unshared.is_some_and(|(_, _, cost)| {
        cost.walked
            .saturating_mul(CROSS_CLAUSE_HOP_COST)
            .saturating_add(row_count)
            <= nested_cost
    });

    CrossClauseCost { cheapest_end, pays }
}

fn per_row_expand_cost(
    pat: &PathPattern,
    shared_vars: &[&SmallName],
    stats: &dyn PatternStats,
) -> u128 {
    if pat.rels.is_empty() {
        return 1;
    }
    let last = pat.nodes.len() - 1;
    let shared_at_start = pat.nodes[0]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));
    let shared_at_end = pat.nodes[last]
        .variable
        .as_ref()
        .is_some_and(|v| shared_vars.contains(&v));

    let (start_node, rel, seed_is_start) = if shared_at_start {
        (
            &pat.nodes[0],
            &pat.rels[0],
            seed_on_rel_start(&pat.rels[0], false),
        )
    } else if shared_at_end {
        let r = &pat.rels[last - 1];
        (&pat.nodes[last], r, seed_on_rel_start(r, true))
    } else {
        (
            &pat.nodes[0],
            &pat.rels[0],
            seed_on_rel_start(&pat.rels[0], false),
        )
    };

    apply_hop_bound(1, start_node, rel, seed_is_start, stats).max(1)
}

/// Populate the per-`(part_idx, clause_idx)` `MatchStrategy` map for one stage's parts.
pub(crate) fn plan_match_strategies(
    parts: &[Vec<Clause>],
    stats: &dyn PatternStats,
) -> BTreeMap<(usize, usize), MatchStrategy> {
    let mut strategies = BTreeMap::new();
    for (part_idx, clauses) in parts.iter().enumerate() {
        plan_part_strategies(part_idx, clauses, stats, &mut strategies);
    }
    strategies
}

struct ClauseScope<'a> {
    bound: &'a HashSet<String>,
    var_labels: &'a HashMap<SmallName, Vec<NamedToken>>,
    est_rows: Option<u128>,
}

fn advance_var_labels(
    var_labels: &mut HashMap<SmallName, Vec<NamedToken>>,
    clause: &Clause,
    bound: &HashSet<String>,
) {
    if let Clause::With { items, .. } = clause {
        let has_star = items.iter().any(|it| matches!(it.expr, Expr::Star));
        let mut next: HashMap<SmallName, Vec<NamedToken>> = if has_star {
            var_labels.clone()
        } else {
            HashMap::new()
        };
        for item in items {
            if matches!(item.expr, Expr::Star) {
                continue;
            }
            let out_name = item.alias.as_ref().or(match &item.expr {
                Expr::Variable(v) => Some(v),
                _ => None,
            });
            let Some(out_name) = out_name else {
                continue;
            };
            match &item.expr {
                Expr::Variable(src) => {
                    if let Some(lbls) = var_labels.get(src) {
                        next.insert(out_name.clone(), lbls.clone());
                    } else {
                        next.remove(out_name);
                    }
                }
                _ => {
                    next.remove(out_name);
                }
            }
        }
        *var_labels = next;
    }
    var_labels.retain(|var, _| var.with_str(|s| bound.contains(s)));
}

fn plan_part_strategies(
    part_idx: usize,
    clauses: &[Clause],
    stats: &dyn PatternStats,
    out: &mut BTreeMap<(usize, usize), MatchStrategy>,
) {
    let mut scope: Vec<String> = Vec::new();
    let mut bound: HashSet<String> = HashSet::new();
    let mut var_labels: HashMap<SmallName, Vec<NamedToken>> = HashMap::new();
    let mut est_rows: Option<u128> = Some(1);

    for (clause_idx, clause) in clauses.iter().enumerate() {
        if let Clause::Match {
            optional,
            match_mode,
            patterns,
            where_clause,
            search,
            ..
        } = clause
        {
            let clause_scope = ClauseScope {
                bound: &bound,
                var_labels: &var_labels,
                est_rows,
            };
            let strategy = select_match_strategy(
                *optional,
                *match_mode,
                patterns,
                where_clause.as_ref(),
                search.is_some(),
                &clause_scope,
                stats,
            );
            out.insert((part_idx, clause_idx), strategy);
            for pat in patterns {
                for node in &pat.nodes {
                    if let Some(var) = &node.variable {
                        if !node.labels.is_empty() {
                            let entry = var_labels.entry(var.clone()).or_default();
                            for lbl in &node.labels {
                                if !entry.contains(lbl) {
                                    entry.push(lbl.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
        est_rows = advance_est_rows(clause, &bound, est_rows, stats);
        let introduced = crate::rewrite::bindings_of(clause, &scope);
        crate::rewrite::advance_scope(&mut scope, &mut bound, clause, &introduced);
        advance_var_labels(&mut var_labels, clause, &bound);
    }
}

fn select_match_strategy(
    optional: bool,
    match_mode: MatchMode,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    has_search: bool,
    scope: &ClauseScope<'_>,
    stats: &dyn PatternStats,
) -> MatchStrategy {
    if optional || has_search || patterns.is_empty() {
        return MatchStrategy::Walker;
    }

    let has_varlen = patterns
        .iter()
        .any(|p| p.rels.iter().any(|r| r.var_length || r.quantified));

    if patterns.iter().any(|p| p.is_shortest_path_function) {
        return MatchStrategy::Walker;
    }

    // 0. Cyclic fixed-length patterns (triangles, 4-cycles, diamonds, cliques):
    // WCOJ multi-way CSR Intersect handles both DifferentRelationships and
    // RepeatableElements (ADR-0749).
    if !has_varlen && plan_wcoj(patterns, where_clause, scope.bound, stats).is_some() {
        return MatchStrategy::WcojIntersect;
    }

    if match_mode == MatchMode::RepeatableElements {
        return if has_varlen && patterns.len() == 1 {
            MatchStrategy::FrontierNfa
        } else {
            MatchStrategy::Walker
        };
    }

    let conjuncts = where_conjuncts_of(where_clause);

    // 1. Mixed fixed + varlen single pattern: cost-based JunctionSplit vs FrontierNfa.
    // Align row-count eligibility with the executor's build-fixed (1 row) and
    // build-varlen (>= HASH_JOIN_MIN_SIDE_ROWS) entry points so EXPLAIN never
    // promises a junction split that 2..127 rows would decline at runtime.
    if patterns.len() == 1 && has_varlen {
        let rows_eligible = scope
            .est_rows
            .is_none_or(|r| r == 1 || r >= HASH_JOIN_MIN_SIDE_ROWS);
        if rows_eligible && junction_split_pays(&patterns[0], &conjuncts, scope.bound, stats) {
            return MatchStrategy::HashJoinJunctionSplit;
        }
        return MatchStrategy::FrontierNfa;
    }

    // 2. Multi-pattern two-way join: cost-based HashJoinTwoPattern vs Walker.
    if patterns.len() == 2 {
        if two_pattern_hash_join_pays(patterns, &conjuncts, scope.bound, stats) {
            return MatchStrategy::HashJoinTwoPattern;
        }
        return MatchStrategy::Walker;
    }

    if patterns.len() > 2 {
        return MatchStrategy::Walker;
    }

    let pat = &patterns[0];
    if pat.needs_gpm() {
        return MatchStrategy::Walker;
    }

    // 3. Cross-clause HashJoin across MATCH ... WITH ... MATCH.
    if let Some(input_rows) = scope.est_rows {
        if cross_clause_hash_join_pays(pat, &conjuncts, scope, input_rows, stats) {
            return MatchStrategy::HashJoinCrossClause;
        }
    }

    MatchStrategy::MorselPipeline
}

fn cross_clause_hash_join_pays(
    pat: &PathPattern,
    conjuncts: &[&Expr],
    scope: &ClauseScope<'_>,
    input_rows: u128,
    stats: &dyn PatternStats,
) -> bool {
    if input_rows < HASH_JOIN_MIN_SIDE_ROWS {
        return false;
    }
    if pat.nodes.len() < 2
        || pat.rels.is_empty()
        || pat.rels.len() != pat.nodes.len() - 1
        || pat.is_shortest_path_function
        || pat.needs_gpm()
    {
        return false;
    }
    if pat.rels.iter().any(|r| {
        r.var_length
            || r.quantified
            || r.variable
                .as_ref()
                .is_some_and(|v| v.with_str(|s| scope.bound.contains(s)))
    }) {
        return false;
    }
    let pat_vars: HashSet<String> = path_pattern_vars(pat).map(|v| v.to_string()).collect();
    if conjuncts
        .iter()
        .any(|c| !relate_ir::all_vars_satisfy(c, |v| pat_vars.contains(v)))
    {
        return false;
    }
    let mut shared: Vec<&SmallName> = Vec::new();
    for n in &pat.nodes {
        if let Some(v) = &n.variable {
            if v.with_str(|s| scope.bound.contains(s)) && !shared.contains(&v) {
                shared.push(v);
            }
        }
    }
    if shared.is_empty() {
        return false;
    }
    shared.sort();
    let needs_enrich = pat.nodes.iter().any(|n| {
        n.variable
            .as_ref()
            .and_then(|v| scope.var_labels.get(v))
            .is_some_and(|lbls| lbls.iter().any(|l| !n.labels.contains(l)))
    });
    let mut enriched;
    let eval_pat = if needs_enrich {
        enriched = pat.clone();
        for node in &mut enriched.nodes {
            if let Some(lbls) = node.variable.as_ref().and_then(|v| scope.var_labels.get(v)) {
                for lbl in lbls {
                    if !node.labels.contains(lbl) {
                        node.labels.push(lbl.clone());
                    }
                }
            }
        }
        &enriched
    } else {
        pat
    };
    evaluate_cross_clause_cost(eval_pat, &shared, conjuncts, input_rows, stats).pays
}

fn two_pattern_hash_join_pays(
    patterns: &[PathPattern],
    conjuncts: &[&Expr],
    bound: &HashSet<String>,
    stats: &dyn PatternStats,
) -> bool {
    if patterns.len() != 2 {
        return false;
    }
    for p in patterns {
        if p.nodes.len() < 2
            || p.rels.is_empty()
            || p.rels.len() != p.nodes.len() - 1
            || p.is_shortest_path_function
            || p.needs_gpm()
            || p.rels.iter().any(|r| r.var_length || r.quantified)
        {
            return false;
        }
        if path_pattern_vars(p).any(|v| v.with_str(|s| bound.contains(s))) {
            return false;
        }
    }

    let a_nodes: HashSet<&SmallName> = patterns[0]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let b_nodes: HashSet<&SmallName> = patterns[1]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let mut shared_nodes: Vec<&SmallName> = a_nodes.intersection(&b_nodes).copied().collect();
    if shared_nodes.is_empty() {
        return false;
    }

    let a_rels: HashSet<&SmallName> = patterns[0]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    let b_rels: HashSet<&SmallName> = patterns[1]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    if a_rels.intersection(&b_rels).next().is_some() {
        return false;
    }
    shared_nodes.sort();

    let unbound = |_: &str| false;
    let side_a = direction_cost(&patterns[0], false, &unbound, conjuncts, stats);
    if matches!(side_a.basis, Basis::Rank) || side_a.walked < HASH_JOIN_MIN_SIDE_ROWS {
        return false;
    }

    let side_b = &patterns[1];
    let per_row = per_row_expand_cost(side_b, &shared_nodes, stats);
    let nested_cost = per_row.saturating_mul(side_a.walked);

    let last = side_b.nodes.len() - 1;
    let est0 = endpoint_estimate(&side_b.nodes[0], &unbound, conjuncts.iter().copied(), stats);
    let est1 = endpoint_estimate(
        &side_b.nodes[last],
        &unbound,
        conjuncts.iter().copied(),
        stats,
    );
    let can_rev = can_reverse_path(side_b, &unbound);
    let (best_est, best_rows) = if can_rev && seed_rows(est1) < seed_rows(est0) {
        (est1, seed_rows(est1))
    } else {
        (est0, seed_rows(est0))
    };

    if matches!(best_est.basis(), Basis::Rank) {
        best_rows.saturating_mul(HASH_JOIN_GUESS_MARGIN) <= nested_cost
    } else {
        best_rows.saturating_add(side_a.walked) <= nested_cost
    }
}

fn advance_est_rows(
    clause: &Clause,
    bound: &HashSet<String>,
    est_rows: Option<u128>,
    stats: &dyn PatternStats,
) -> Option<u128> {
    match clause {
        Clause::Match {
            optional,
            patterns,
            where_clause,
            ..
        } => {
            let conjuncts = where_conjuncts_of(where_clause.as_ref());
            let mut rows = est_rows?;
            let mut local_bound = bound.clone();
            for pat in patterns {
                let bound_fn = |name: &str| local_bound.contains(name);
                let pat_rows = estimate_pattern_rows(pat, &bound_fn, &conjuncts, rows, stats)?;
                rows = if *optional {
                    rows.max(pat_rows)
                } else {
                    pat_rows
                };
                for v in path_pattern_vars(pat) {
                    local_bound.insert(v.to_string());
                }
            }
            Some(rows)
        }
        Clause::With {
            items,
            group_by,
            limit,
            ..
        } => {
            let mut rows = if is_ungrouped_agg(items, group_by.as_deref()) {
                Some(1)
            } else {
                est_rows
            };
            if let Some(Expr::Int(n)) = limit {
                if *n >= 0 {
                    let lim = *n as u128;
                    rows = Some(rows.map_or(lim, |r| r.min(lim)));
                }
            }
            rows
        }
        Clause::Unwind { expression, .. } => {
            let base = est_rows?;
            match expression {
                Expr::List(items) => Some(base.saturating_mul(items.len() as u128)),
                _ => None,
            }
        }
        Clause::Create { .. }
        | Clause::Merge { .. }
        | Clause::Set { .. }
        | Clause::Remove { .. }
        | Clause::Delete { .. }
        | Clause::Foreach { .. }
        | Clause::Use { .. } => est_rows,
        _ => None,
    }
}

fn is_ungrouped_agg(items: &[Projection], group_by: Option<&[Expr]>) -> bool {
    let has_agg = items.iter().any(|it| is_agg_expr(&it.expr));
    if !has_agg {
        return false;
    }
    match group_by {
        Some(keys) => keys.is_empty(),
        None => items.iter().all(|it| is_agg_expr(&it.expr)),
    }
}

fn estimate_pattern_rows(
    pat: &PathPattern,
    bound: &impl Fn(&str) -> bool,
    conjuncts: &[&Expr],
    input_rows: u128,
    stats: &dyn PatternStats,
) -> Option<u128> {
    let first = pat.nodes.first()?;
    let hops = pat
        .nodes
        .iter()
        .zip(pat.rels.iter())
        .map(|(node, rel)| (node, rel, seed_on_rel_start(rel, false)));
    let start_bound = first.variable.as_ref().is_some_and(|v| v.with_str(bound));
    if start_bound {
        return Some(walk_cost(Estimate::Measured(input_rows), hops, stats));
    }
    let est = endpoint_estimate(first, bound, conjuncts.iter().copied(), stats);
    if matches!(est.basis(), Basis::Rank) {
        return None;
    }
    let walked = walk_cost(est, hops, stats);
    Some(input_rows.saturating_mul(walked))
}
