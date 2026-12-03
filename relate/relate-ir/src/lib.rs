mod aggregates;
mod ast;
mod recognize;
mod search;
mod walk;
mod walk_query;

pub use aggregates::{
    aggregate_arity, classify_aggregate, is_agg_call, is_agg_expr, is_agg_fn, AggregateArity,
    AggregateKind, AGGREGATES, SINGLE_INPUT_AGGREGATES,
};
pub use ast::*;
// `var_prop` and `var_prop_owned` are re-exported by `pub use ast::*`
// above: they are pure `Expr`-shape recognizers and live in `ast`
// beside the type they recognize (one-way dependency, `recognize` ->
// `ast`).
pub use recognize::{flip_cmp, key_of, orient, orient_side, var_key_side};
pub use search::*;
pub use walk::{
    all_vars_satisfy, correlated_reads, each_element_binding_name, each_group_binding_name,
    exists_outer_vars, expr_row_vars, expr_vars, label_expr_vars, map_projection_shorthand_names,
    path_defers_qpp_predicates, path_pattern_vars, qpp_predicate_split, qpp_predicates,
    references_any, root_variable, single_var_of, try_map_scope_children, walk_scope_children,
    ChildScope, QppPredicateSplit,
};
pub use walk_query::{
    any_pattern_payload, clause_read_vars, path_pattern_mentions, pattern_anchor_variables,
    pattern_node_anchor_variables, patterns_share_an_anchor, walk_clauses, walk_clauses_with_roles,
    walk_pattern_elements, walk_pattern_payloads, walk_query, ExprRole, PatternPayload,
};
