//! Length-only named path rewrite.
//!
//! When a `MATCH` or `OPTIONAL MATCH` binds a path variable `p` whose only
//! downstream uses are `length(p)`, `size(relationships(p))`, or
//! `size(nodes(p))` (with at least one such use), the executor never needs a
//! materialized `Value::Path` nor anonymous `__node`/`__trail` stubs:
//!
//! - **Case A (fixed-length non-optional `MATCH`):** every match has the exact
//!   hop count `k = pat.rels.len()`, so `length(p)` / `size(relationships(p))`
//!   folds to `k`, `size(nodes(p))` folds to `k + 1`, and `pat.variable` is
//!   cleared — unlocking unnamed-path fast paths (`MorselPipeline`, `Batch`,
//!   `HashJoin`, etc.).
//! - **Case B (bounded var-length `MATCH`, or `OPTIONAL MATCH`):** a synthetic
//!   integer variable (`pat.length_variable`) receives the traversed hop count
//!   (or `null` on an `OPTIONAL MATCH` miss), `pat.variable` is cleared,
//!   `pat.rebuild_elements()` restores the compact alternating element view so
//!   `needs_gpm()` remains the single authoritative dispatch predicate,
//!   `length(p)` / `size(relationships(p))` rewrites to that variable, and
//!   `size(nodes(p))` rewrites to `<var> + 1` (preserving Cypher `null + 1 =
//!   null` propagation).
//!
//! Runs after validation on top-level entering-row-free query parts, ahead of
//! pattern ordering and match-strategy selection.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use relate_ir::{
    BinaryOp, ChildScope, Clause, Expr, MapProjectionItem, MatchMode, PathPattern, Projection,
    Query,
};
use relate_names::SmallName;

use crate::rewrite_exprs::{self, ClauseRewriter, ClauseValidator};

enum PathLenUse {
    RelCount,
    NodeCount,
}

enum LengthReplacement {
    Const(i64),
    Var(SmallName),
}

impl LengthReplacement {
    fn expr_for(&self, use_kind: PathLenUse) -> Expr {
        match (self, use_kind) {
            (Self::Const(k), PathLenUse::RelCount) => Expr::Int(*k),
            (Self::Const(k), PathLenUse::NodeCount) => Expr::Int(*k + 1),
            (Self::Var(name), PathLenUse::RelCount) => Expr::Variable(name.clone()),
            (Self::Var(name), PathLenUse::NodeCount) => Expr::Binary {
                op: BinaryOp::Add,
                left: Box::new(Expr::Variable(name.clone())),
                right: Box::new(Expr::Int(1)),
            },
        }
    }
}

struct ValidateCtx<'a> {
    target: &'a SmallName,
    uses: usize,
}

impl ClauseValidator for ValidateCtx<'_> {
    fn name_conflicts(&self, name: &SmallName) -> bool {
        name == self.target
    }

    fn visit_expr(&mut self, expr: &Expr) -> bool {
        validate_expr(expr, self)
    }
}

struct RewriteCtx<'a> {
    target: &'a SmallName,
    repl: &'a LengthReplacement,
}

impl ClauseRewriter for RewriteCtx<'_> {
    fn name_conflicts(&self, name: &SmallName) -> bool {
        name == self.target
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> bool {
        rewrite_expr_in_place(expr, self)
    }
}

enum DownstreamStep {
    Continue,
    ScopeEnded,
    BailOut,
}

/// Rewrite every eligible length-only named path in `clauses`.
pub(crate) fn rewrite_length_only_paths(clauses: &mut [Clause]) {
    let mut all_names = collect_all_names(clauses);
    let mut in_scope: HashSet<SmallName> = HashSet::new();

    for idx in 0..clauses.len() {
        if let Clause::Match {
            optional,
            match_mode,
            patterns,
            search,
            ..
        } = &clauses[idx]
        {
            if search.is_none() {
                let optional = *optional;
                let match_mode = *match_mode;
                let pat_count = patterns.len();
                for pat_idx in 0..pat_count {
                    try_rewrite_pattern(
                        &mut clauses[idx..],
                        pat_idx,
                        optional,
                        match_mode,
                        &in_scope,
                        &mut all_names,
                    );
                }
            }
        }
        advance_scope(&clauses[idx], &mut in_scope);
    }
}

fn try_rewrite_pattern(
    tail: &mut [Clause],
    pat_idx: usize,
    optional: bool,
    match_mode: MatchMode,
    in_scope: &HashSet<SmallName>,
    all_names: &mut HashSet<String>,
) {
    let (path_var, replacement) = {
        let Clause::Match { patterns, .. } = &tail[0] else {
            return;
        };
        let pat = &patterns[pat_idx];
        let Some(path_var) = pat.variable.clone() else {
            return;
        };
        if !pattern_is_candidate(pat, &path_var, patterns, pat_idx, in_scope) {
            return;
        }
        let Some(replacement) = choose_replacement(pat, &path_var, optional, match_mode, all_names)
        else {
            return;
        };
        (path_var, replacement)
    };

    // Pass 1: read-only validation (zero cloning). Only mutate in place once
    // every reference in scope is proven to be a length/size form with ≥1 use.
    if !can_rewrite_tail(tail, &path_var) {
        return;
    }

    // Pass 2: in-place rewrite over the validated tail.
    let mut ctx = RewriteCtx {
        target: &path_var,
        repl: &replacement,
    };
    let (head, rest) = tail.split_at_mut(1);
    if let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &mut head[0]
    {
        for pat in patterns.iter_mut() {
            let ok = rewrite_exprs::rewrite_pattern_exprs(pat, &mut |e| {
                rewrite_expr_in_place(e, &mut ctx)
            });
            debug_assert!(ok, "validated pattern rewrite must succeed");
        }
        let ok = rewrite_exprs::rewrite_opt_expr(where_clause, &mut |e| {
            rewrite_expr_in_place(e, &mut ctx)
        });
        debug_assert!(ok, "validated WHERE rewrite must succeed");

        patterns[pat_idx].variable = None;
        if let LengthReplacement::Var(ref synth) = replacement {
            patterns[pat_idx].length_variable = Some(Box::new(synth.clone()));
            patterns[pat_idx].rebuild_elements();
            all_names.insert(synth.to_string());
        }
    }

    for clause in rest {
        match rewrite_downstream_clause(clause, &mut ctx) {
            DownstreamStep::Continue => {}
            DownstreamStep::ScopeEnded => break,
            DownstreamStep::BailOut => {
                debug_assert!(false, "validated downstream rewrite must succeed");
                break;
            }
        }
    }
}

fn can_rewrite_tail(tail: &[Clause], target: &SmallName) -> bool {
    let mut vctx = ValidateCtx { target, uses: 0 };

    if let Clause::Match {
        patterns,
        where_clause,
        ..
    } = &tail[0]
    {
        for pat in patterns {
            if !rewrite_exprs::visit_pattern_exprs(pat, &mut |e| validate_expr(e, &mut vctx)) {
                return false;
            }
        }
        if !rewrite_exprs::visit_opt_expr(where_clause, &mut |e| validate_expr(e, &mut vctx)) {
            return false;
        }
    }

    for clause in &tail[1..] {
        match validate_downstream_clause(clause, &mut vctx) {
            DownstreamStep::Continue => {}
            DownstreamStep::ScopeEnded => break,
            DownstreamStep::BailOut => return false,
        }
    }

    vctx.uses > 0
}

fn pattern_is_candidate(
    pat: &PathPattern,
    path_var: &SmallName,
    all_patterns: &[PathPattern],
    pat_idx: usize,
    in_scope: &HashSet<SmallName>,
) -> bool {
    if pat.subpath_variable.is_some()
        || pat.length_variable.is_some()
        || pat.selector.is_some()
        || pat.mode.is_some()
        || pat.where_clause.is_some()
        || pat.is_shortest_path_function
        || pat.nodes.is_empty()
        || pat.nodes.len() != pat.rels.len() + 1
        || in_scope.contains(path_var)
    {
        return false;
    }
    if pat
        .nodes
        .iter()
        .any(|n| n.variable.as_ref() == Some(path_var))
        || pat
            .rels
            .iter()
            .any(|r| r.variable.as_ref() == Some(path_var))
    {
        return false;
    }
    for (idx, other) in all_patterns.iter().enumerate() {
        if idx != pat_idx && pattern_binds(other, path_var) {
            return false;
        }
    }
    true
}

fn choose_replacement(
    pat: &PathPattern,
    path_var: &SmallName,
    optional: bool,
    match_mode: MatchMode,
    all_names: &HashSet<String>,
) -> Option<LengthReplacement> {
    let all_fixed = pat.rels.iter().all(|r| !r.var_length && !r.quantified);
    if all_fixed && !optional {
        return Some(LengthReplacement::Const(pat.rels.len() as i64));
    }
    if match_mode == MatchMode::RepeatableElements {
        return None;
    }
    let has_inline_where = pat.nodes.iter().any(|n| n.where_clause.is_some())
        || pat.rels.iter().any(|r| r.where_clause.is_some());
    if has_inline_where {
        return None;
    }
    if !pat
        .rels
        .iter()
        .all(|r| !r.quantified && (!r.var_length || r.max_hops.is_some()))
    {
        return None;
    }
    Some(LengthReplacement::Var(mint_length_var(path_var, all_names)))
}

fn mint_length_var(path_var: &SmallName, existing: &HashSet<String>) -> SmallName {
    let base = path_var.with_str(|text| format!("__plen_{text}"));
    if !existing.contains(&base) {
        return SmallName::from_name(&base);
    }
    let mut suffix = 1usize;
    loop {
        let candidate = format!("{base}_{suffix}");
        if !existing.contains(&candidate) {
            return SmallName::from_name(&candidate);
        }
        suffix += 1;
    }
}

fn validate_downstream_clause(clause: &Clause, ctx: &mut ValidateCtx<'_>) -> DownstreamStep {
    match clause {
        Clause::With {
            items,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            if !validate_projection_clause(
                items,
                group_by.as_deref(),
                order,
                skip,
                limit,
                where_clause,
                ctx,
            ) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Return {
            items,
            group_by,
            order,
            skip,
            limit,
            ..
        } => {
            if !validate_projection_clause(
                items,
                group_by.as_deref(),
                order,
                skip,
                limit,
                &None,
                ctx,
            ) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        other => {
            if rewrite_exprs::visit_non_projection_clause(other, ctx) {
                DownstreamStep::Continue
            } else {
                DownstreamStep::BailOut
            }
        }
    }
}

fn rewrite_downstream_clause(clause: &mut Clause, ctx: &mut RewriteCtx<'_>) -> DownstreamStep {
    match clause {
        Clause::With {
            items,
            group_by,
            order,
            skip,
            limit,
            where_clause,
            ..
        } => {
            if !rewrite_projection_clause(items, group_by, order, skip, limit, where_clause, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        Clause::Return {
            items,
            group_by,
            order,
            skip,
            limit,
            ..
        } => {
            let mut no_where = None;
            if !rewrite_projection_clause(items, group_by, order, skip, limit, &mut no_where, ctx) {
                return DownstreamStep::BailOut;
            }
            DownstreamStep::ScopeEnded
        }
        other => {
            if rewrite_exprs::rewrite_non_projection_clause(other, ctx) {
                DownstreamStep::Continue
            } else {
                DownstreamStep::BailOut
            }
        }
    }
}

fn validate_projection_clause(
    items: &[Projection],
    group_by: Option<&[Expr]>,
    order: &[relate_ir::OrderItem],
    skip: &Option<Expr>,
    limit: &Option<Expr>,
    where_clause: &Option<Expr>,
    ctx: &mut ValidateCtx<'_>,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
        return false;
    }
    let shadows_target = items
        .iter()
        .enumerate()
        .any(|(index, item)| ctx.target.with_str(|t| item.output_name(index) == t));
    if shadows_target && group_by.is_some() {
        return false;
    }
    if !items.iter().all(|item| validate_expr(&item.expr, ctx)) {
        return false;
    }
    if let Some(keys) = group_by {
        if !keys.iter().all(|expr| validate_expr(expr, ctx)) {
            return false;
        }
    }
    if !rewrite_exprs::visit_opt_expr(skip, &mut |e| validate_expr(e, ctx))
        || !rewrite_exprs::visit_opt_expr(limit, &mut |e| validate_expr(e, ctx))
    {
        return false;
    }
    if !shadows_target {
        if !order.iter().all(|item| validate_expr(&item.expr, ctx)) {
            return false;
        }
        if !rewrite_exprs::visit_opt_expr(where_clause, &mut |e| validate_expr(e, ctx)) {
            return false;
        }
    }
    true
}

fn rewrite_projection_clause(
    items: &mut [Projection],
    group_by: &mut Option<Vec<Expr>>,
    order: &mut [relate_ir::OrderItem],
    skip: &mut Option<Expr>,
    limit: &mut Option<Expr>,
    where_clause: &mut Option<Expr>,
    ctx: &mut RewriteCtx<'_>,
) -> bool {
    if items.iter().any(|item| matches!(item.expr, Expr::Star)) {
        return false;
    }
    let shadows_target = items
        .iter()
        .enumerate()
        .any(|(index, item)| ctx.target.with_str(|t| item.output_name(index) == t));
    if shadows_target && group_by.is_some() {
        return false;
    }
    for (index, item) in items.iter_mut().enumerate() {
        if item.alias.is_none() && expr_mentions(&item.expr, ctx.target) {
            item.alias = Some(SmallName::from_name(&item.output_name(index)));
        }
        if !rewrite_expr_in_place(&mut item.expr, ctx) {
            return false;
        }
    }
    if let Some(keys) = group_by.as_deref_mut() {
        if !rewrite_exprs::rewrite_expr_slice(keys, &mut |e| rewrite_expr_in_place(e, ctx)) {
            return false;
        }
    }
    if !rewrite_exprs::rewrite_opt_expr(skip, &mut |e| rewrite_expr_in_place(e, ctx))
        || !rewrite_exprs::rewrite_opt_expr(limit, &mut |e| rewrite_expr_in_place(e, ctx))
    {
        return false;
    }
    if !shadows_target {
        if !order
            .iter_mut()
            .all(|item| rewrite_expr_in_place(&mut item.expr, ctx))
        {
            return false;
        }
        if !rewrite_exprs::rewrite_opt_expr(where_clause, &mut |e| rewrite_expr_in_place(e, ctx)) {
            return false;
        }
    }
    true
}

fn rewrite_expr_in_place(expr: &mut Expr, ctx: &mut RewriteCtx<'_>) -> bool {
    let Some(next) = rewrite_expr(expr, ctx) else {
        return false;
    };
    *expr = next;
    true
}

fn classify_path_len_use(expr: &Expr, target: &SmallName) -> Option<PathLenUse> {
    let Expr::Function {
        name,
        distinct: false,
        args,
    } = expr
    else {
        return None;
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    if name.with_str(|s| s.eq_ignore_ascii_case("length")) {
        return matches!(arg, Expr::Variable(v) if v == target).then_some(PathLenUse::RelCount);
    }
    if name.with_str(|s| s.eq_ignore_ascii_case("size")) {
        let Expr::Function {
            name: inner_name,
            distinct: false,
            args: inner_args,
        } = arg
        else {
            return None;
        };
        let [Expr::Variable(v)] = inner_args.as_slice() else {
            return None;
        };
        if v != target {
            return None;
        }
        if inner_name.with_str(|s| s.eq_ignore_ascii_case("relationships")) {
            return Some(PathLenUse::RelCount);
        }
        if inner_name.with_str(|s| s.eq_ignore_ascii_case("nodes")) {
            return Some(PathLenUse::NodeCount);
        }
    }
    None
}

/// Read-only scope-respecting validation: returns `false` if `ctx.target` is
/// referenced anywhere outside `length(p)` / `size(relationships(p))` /
/// `size(nodes(p))`, counting valid uses in `ctx.uses`.
fn validate_expr(expr: &Expr, ctx: &mut ValidateCtx<'_>) -> bool {
    if classify_path_len_use(expr, ctx.target).is_some() {
        ctx.uses += 1;
        return true;
    }
    match expr {
        Expr::Variable(name) if name == ctx.target => false,
        Expr::MapProjection { expr: base, items } => {
            if !validate_expr(base, ctx) {
                return false;
            }
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { value, .. } => {
                        if !validate_expr(value, ctx) {
                            return false;
                        }
                    }
                    MapProjectionItem::Variable { name } => {
                        if name == ctx.target {
                            return false;
                        }
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {}
                }
            }
            true
        }
        Expr::PatternPred { path } | Expr::ShortestPath { path, .. } => {
            !pattern_binds(path, ctx.target)
                && rewrite_exprs::visit_pattern_exprs(path, &mut |e| validate_expr(e, ctx))
        }
        Expr::ExistsSubquery { query }
        | Expr::CountSubquery { query }
        | Expr::CollectSubquery { query, .. } => !subquery_mentions_or_star(query, ctx.target),
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in path_length::validate_expr: {other:?}"
            );
            let mut ok = true;
            relate_ir::walk_scope_children(other, &mut |child, scope| {
                if !ok {
                    return;
                }
                match scope {
                    ChildScope::Enclosing => {
                        if !validate_expr(child, ctx) {
                            ok = false;
                        }
                    }
                    ChildScope::Element(bound) => {
                        if !bound.iter().any(|b| b == ctx.target) && !validate_expr(child, ctx) {
                            ok = false;
                        }
                    }
                }
            });
            ok
        }
    }
}

/// Scope-respecting expression rewrite (called only after [`validate_expr`]
/// has proven every use of `ctx.target` is a valid length/size form).
fn rewrite_expr(expr: &Expr, ctx: &mut RewriteCtx<'_>) -> Option<Expr> {
    if let Some(use_kind) = classify_path_len_use(expr, ctx.target) {
        return Some(ctx.repl.expr_for(use_kind));
    }
    match expr {
        Expr::Variable(name) if name == ctx.target => None,
        Expr::MapProjection { expr: base, items } => {
            let base = Box::new(rewrite_expr(base, ctx)?);
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    MapProjectionItem::KeyValue { key, value } => {
                        out.push(MapProjectionItem::KeyValue {
                            key: key.clone(),
                            value: rewrite_expr(value, ctx)?,
                        });
                    }
                    MapProjectionItem::Variable { name } => {
                        if name == ctx.target {
                            return None;
                        }
                        out.push(MapProjectionItem::Variable { name: name.clone() });
                    }
                    MapProjectionItem::Property { .. } | MapProjectionItem::AllProperties => {
                        out.push(item.clone());
                    }
                }
            }
            Some(Expr::MapProjection {
                expr: base,
                items: out,
            })
        }
        Expr::PatternPred { path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_exprs::rewrite_pattern_exprs(&mut cloned, &mut |e| {
                rewrite_expr_in_place(e, ctx)
            }) {
                return None;
            }
            Some(Expr::PatternPred { path: cloned })
        }
        Expr::ShortestPath { all, path } => {
            if pattern_binds(path, ctx.target) {
                return None;
            }
            let mut cloned = path.clone();
            if !rewrite_exprs::rewrite_pattern_exprs(&mut cloned, &mut |e| {
                rewrite_expr_in_place(e, ctx)
            }) {
                return None;
            }
            Some(Expr::ShortestPath {
                all: *all,
                path: cloned,
            })
        }
        Expr::ExistsSubquery { query }
        | Expr::CountSubquery { query }
        | Expr::CollectSubquery { query, .. } => {
            if subquery_mentions_or_star(query, ctx.target) {
                return None;
            }
            Some(expr.clone())
        }
        other => {
            debug_assert!(
                !other.is_scope_bearing(),
                "unhandled scope-bearing variant in path_length::rewrite_expr: {other:?}"
            );
            relate_ir::try_map_scope_children(other, &mut |child, scope| match scope {
                ChildScope::Enclosing => rewrite_expr(child, ctx).ok_or(()),
                ChildScope::Element(bound) => {
                    if bound.iter().any(|b| b == ctx.target) {
                        Ok(child.clone())
                    } else {
                        rewrite_expr(child, ctx).ok_or(())
                    }
                }
            })
            .ok()
        }
    }
}

fn expr_mentions(expr: &Expr, target: &SmallName) -> bool {
    !relate_ir::all_vars_satisfy(expr, |var| target != var)
}

fn subquery_mentions_or_star(query: &Query, target: &SmallName) -> bool {
    let hit = Cell::new(false);
    relate_ir::walk_query(
        query,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |name| {
                if name == target {
                    hit.set(true);
                }
            });
        },
        &mut |expr| match expr {
            Expr::Star => hit.set(true),
            Expr::Variable(v) if v == target => hit.set(true),
            Expr::MapProjection { items, .. }
                if relate_ir::map_projection_shorthand_names(items).any(|name| name == target) =>
            {
                hit.set(true);
            }
            _ => {}
        },
    );
    hit.get()
}

fn for_each_clause_binding(clause: &Clause, sink: &mut impl FnMut(&SmallName)) {
    match clause {
        Clause::Match {
            patterns, search, ..
        } => {
            for pat in patterns {
                for name in relate_ir::pattern_anchor_variables(pat) {
                    sink(&name);
                }
            }
            if let Some(score) = search.as_deref().and_then(|s| s.score_var.as_ref()) {
                sink(score);
            }
        }
        Clause::Create { patterns } => {
            for pat in patterns {
                for name in relate_ir::pattern_anchor_variables(pat) {
                    sink(&name);
                }
            }
        }
        Clause::Merge { pattern, .. } => {
            for name in relate_ir::pattern_anchor_variables(pattern) {
                sink(&name);
            }
        }
        Clause::Unwind { alias, .. } => sink(alias),
        Clause::LoadCsv { variable, .. } => sink(variable),
        Clause::Foreach { variable, .. } => sink(variable),
        Clause::Call { yield_items, .. } => {
            for (name, alias) in yield_items.items() {
                sink(alias.as_ref().unwrap_or(name));
            }
        }
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            for item in items {
                if let Some(alias) = &item.alias {
                    sink(alias);
                }
            }
        }
        _ => {}
    }
}

fn pattern_binds(pattern: &PathPattern, target: &SmallName) -> bool {
    relate_ir::pattern_anchor_variables(pattern)
        .iter()
        .any(|name| name == target)
}

fn collect_all_names(clauses: &[Clause]) -> HashSet<String> {
    let names = RefCell::new(HashSet::new());
    relate_ir::walk_clauses(
        clauses,
        &mut |clause| {
            for_each_clause_binding(clause, &mut |binding| {
                names.borrow_mut().insert(binding.to_string());
            });
        },
        &mut |expr| match expr {
            Expr::Variable(v) => {
                names.borrow_mut().insert(v.to_string());
            }
            Expr::MapProjection { items, .. } => {
                let mut set = names.borrow_mut();
                for name in relate_ir::map_projection_shorthand_names(items) {
                    set.insert(name.to_string());
                }
            }
            _ => {}
        },
    );
    names.into_inner()
}

fn advance_scope(clause: &Clause, in_scope: &mut HashSet<SmallName>) {
    match clause {
        Clause::With { items, .. } => {
            let has_star = items.iter().any(|item| matches!(item.expr, Expr::Star));
            if !has_star {
                in_scope.clear();
            }
            for (index, item) in items.iter().enumerate() {
                if !matches!(item.expr, Expr::Star) {
                    in_scope.insert(SmallName::from_name(&item.output_name(index)));
                }
            }
        }
        Clause::Return { .. } => {
            in_scope.clear();
        }
        Clause::CallSubquery { query, .. } => {
            relate_ir::walk_query(
                query,
                &mut |c| {
                    for_each_clause_binding(c, &mut |name| {
                        in_scope.insert(name.clone());
                    });
                },
                &mut |_| {},
            );
        }
        Clause::Conditional {
            branches,
            else_query,
        } => {
            for (_, body) in branches {
                relate_ir::walk_query(
                    body,
                    &mut |c| {
                        for_each_clause_binding(c, &mut |name| {
                            in_scope.insert(name.clone());
                        });
                    },
                    &mut |_| {},
                );
            }
            if let Some(body) = else_query {
                relate_ir::walk_query(
                    body,
                    &mut |c| {
                        for_each_clause_binding(c, &mut |name| {
                            in_scope.insert(name.clone());
                        });
                    },
                    &mut |_| {},
                );
            }
        }
        other => {
            for_each_clause_binding(other, &mut |name| {
                in_scope.insert(name.clone());
            });
        }
    }
}

#[cfg(test)]
#[path = "path_length_tests.rs"]
mod tests;
