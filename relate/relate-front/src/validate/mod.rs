//! Semantic validation passes for Cypher statements, run by
//! [`crate::lower::lower_statement`] before lowering.
//!
//! The family is split by concern:
//!
//! - [`show`]: `SHOW …`/`TERMINATE …` column and composability rules
//!   (CIP-42/46/84/123/157/187/242/253).
//! - [`scope`]: cross-clause variable binding and usage-type tracking
//!   (`VariableAlreadyBound` / `VariableTypeConflict`, keyed on the *reuse*
//!   usage, matching the openCypher TCK).
//! - [`search`]: the CIP-224 SEARCH-clause rules that don't fit a generic
//!   scope tracker (binding-variable reference, SCORE conflicts, pattern
//!   shape, per-index CIP-225/240 kind restrictions).
//! - [`writes`]: CREATE/MERGE pattern legality (single relationship type,
//!   direction, no variable length, no QPPs, parameter property maps,
//!   CIP-156 dynamic label quantifier rules).
//! - [`self_reference`]: the 42I58 same-clause created-entity reference rule
//!   (Cypher 25), both the property-value half and the dynamic-label half,
//!   in its exact-scope and conservative tiers (ADR-0513).
//! - [`dynamic`]: compile-time rejection of constant dynamic property-key
//!   and label/type operands (LABS-709), riding the whole-tree walk's
//!   operand visit.
//! - [`expressions`]: expression-position rules (pattern predicates in
//!   WHERE, patterns in projections/SET values, property access on paths,
//!   `labels()`/`type()` entity argument rules, DELETE targets).
//! - [`aggregation`]: aggregation semantics (nesting, non-constant
//!   arguments, grouping-key ambiguity, ORDER BY aggregation rules,
//!   aggregation in list comprehensions).
//! - [`functions`]: the canonical known-function registry
//!   (`KNOWN_FUNCTIONS`, `is_known_function`) the planner binds against, and
//!   the ADR-0497 preview-name admission gate
//!   (`validate_function_admission`).
//! - [`static_literal`]: the literal-type/constant vocabulary the static
//!   rules share (`LiteralValueKind`, the constant fold, the arithmetic-operator
//!   set).
//! - [`boolean_position`]: the boolean-position policy (the literal,
//!   list and derived-type rules) every boolean position reads.
//! - [`static_result`]: the derived result type a boolean position reads
//!   beyond the literal rule (a builtin call's declared return, the
//!   arithmetic operators' result domain).
//! - [`boolean_scope`]: the scope-ordered boolean-position pass — the
//!   positions whose operand a binding decides (a `WITH` projection, an
//!   `UNWIND` element, a pattern binding).
//! - [`static_types`]: the operator rules decidable from *literal* operand
//!   types (boolean-operator operands, `IN` lists, `properties()`,
//!   quantifier/arithmetic mismatches).
//! - [`page_bounds`]: the `LIMIT`/`SKIP`/`OFFSET` compile-time rules, in the
//!   constant-ness and value-domain tiers that `RETURN`/`WITH` own and the
//!   CIP-168 standalone page statement partly shares (its module doc states
//!   the split).
//! - [`static_calls`]: the builtin calls whose literal argument types or
//!   value domains the statement text decides (`vector*`, `char_length`,
//!   `nullif`/`format` arity, `replace` limit, temporal constructors,
//!   quantifier/`allReduce` operands, path-selector counts, `IN TRANSACTIONS`
//!   concurrency).
//! - [`structure`]: clause-composition rules (USE placement, NEXT chains,
//!   UNION column shapes, duplicate column names, relationship
//!   uniqueness).
//! - [`match_shape`]: `MATCH` graph-pattern shape rules (a path variable in
//!   a quantified path pattern, a group `WHERE` reading an out-of-scope path
//!   variable, strict-interior variable reuse under `REPEATABLE ELEMENTS`);
//!   the parser owns the shape rejections that need pre-AST information
//!   (42N42, the path/sub-path name clash).
//! - [`delete`]: the DELETE-target admission policy (`check_delete_expr`,
//!   the one stated rule the executor's runtime fold cites); the
//!   scope-coupled clause dispatch stays in [`expressions`].
//!
//! This module's root holds the ADR-0257 nesting-depth guard
//! ([`validate_nesting_depth`]), the nested-statement validation battery
//! ([`validate_statement_tree`]), the CIP-150 preview-gate predicates, and
//! the canonical error constructor every pass shares
//! ([`EngineError::duplicate_variable`]; the outer-scope collision constructor
//! [`crate::call_scope::duplicate_outer_variable`] lives at the crate root
//! beside its consumers). The generic AST
//! helpers those passes build on — the collectors, the per-clause
//! scope-introduction fold ([`crate::ast::collect::clause_introduced_names`]),
//! the UNION-chain enumeration and the walker family — live in
//! [`crate::ast`], which this module consumes downward.

use relate_core::PreviewFeatures;
use relate_error::{EngineError, ErrorKind};
use relate_model::HasSpan;
use relate_parser::{Clause, Expr, ExprKind, PreambleMode, Statement};

mod aggregation;
mod boolean_position;
mod boolean_scope;
mod call_sites;
mod delete;
mod dynamic;
mod expressions;
mod float16_gate;
mod functions;
mod graph_type_gate;
mod index_hint;
mod match_shape;
mod options_keys;
mod page_bounds;
mod pattern;
mod preview_detectors;
mod safe_mode;
mod scope;
mod search;
mod self_reference;
mod set_map_source;
mod show;
mod static_args;
mod static_arithmetic;
mod static_calls;
mod static_literal;
mod static_reduce;
mod static_result;
mod static_types;
mod structure;
mod writes;

pub(crate) use self::aggregation::{alias_shadows_its_own_base, is_aliased, non_aggregating_items};
pub use self::aggregation::{
    validate_aggregation_semantics, validate_clause_slots, validate_expression_slots,
    validate_order_by_aggregation,
};
pub(crate) use self::call_sites::{validate_call_sites, CallSite};
pub(crate) use self::expressions::reject_aggregate_call_args;
pub use self::expressions::validate_expression_constraints;
pub(crate) use self::functions::validate_function_admission;
pub use self::functions::{
    every_name_gate, function_passes_name_gate, gated_function_names, is_known_function,
    KNOWN_FUNCTIONS, SYNTAX_FORM_FUNCTIONS,
};
pub use self::index_hint::validate_index_hints;
pub use self::match_shape::validate_match_shape;
pub(crate) use self::match_shape::validate_shortest_path_expr_shape;
pub use self::page_bounds::validate_limit_skip;
pub(crate) use self::safe_mode::validate_statement_shape;
pub use self::scope::validate_variable_types;
pub(crate) use self::search::validate_search_clauses;
pub(crate) use self::self_reference::validate_create_self_reference_conservative;
use self::set_map_source::validate_set_map_sources;
pub use self::show::{
    validate_show_column_names, validate_show_composability, validate_show_output_uniqueness,
    validate_show_requires_yield_before_return, validate_show_system_graph_reads,
};
pub use self::static_calls::validate_static_call_types;
pub use self::static_types::validate_static_operator_types;
pub(crate) use self::structure::validate_projection_names;
pub use self::structure::{
    validate_count_subquery_union_shapes, validate_expr_traversal_bounds, validate_foreach_body,
    validate_next_no_admin_commands, validate_relationship_uniqueness,
    validate_shortest_path_mixing, validate_traversal_bounds, validate_union_columns,
    validate_use_placement,
};
use self::structure::{validate_expression_body, ExpressionBody};
pub use self::writes::WriteClause;
pub(crate) use self::writes::{
    validate_expr_param_property_shorthand, validate_param_property_shorthand,
    validate_set_remove_label_no_any,
};

/// The store's resolved preview set, carried into lowering so the gates
/// that do not parse syntax can read it: today the ADR-0497
/// function-name admission gate. The default is every gate
/// closed -- the dialect floor. One struct so a nested or speculative
/// lowering inherits its caller's dialect by plain field copy; a gate that
/// only *detects* a construct (`chronological-comparisons`,
/// `float16-coordinate-types`, …) never lands here: its floor form is
/// unchanged, so it fails closed in the front's detector loop instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ValidateOptions {
    /// The store's `RELATE_PREVIEW` set (ADR-0371). Every validation
    /// gate derives its own on/off state from the one set, so a gate cannot
    /// drift from the store's opt-in.
    pub preview: PreviewFeatures,
}

/// The admission policy a statement is parsed and lowered under (LABS-680,
/// ADR-0477): the traversal-depth limit (LABS-610) plus the opt-in safe
/// mode's shape rules. One `Copy` carrier, so adding a policy knob does not
/// grow the lowering entry-point signature again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementPolicy {
    /// Refuse the agent-typical dangerous shapes safe mode bans.
    pub safe_mode: bool,
    /// The largest explicit traversal hop bound the statement may ask for.
    pub max_traversal_depth: u32,
}

impl StatementPolicy {
    /// The safe-off policy: no safe mode, with the given traversal limit.
    pub fn unsafened(max_traversal_depth: u32) -> Self {
        Self {
            safe_mode: false,
            max_traversal_depth,
        }
    }
}

impl Default for StatementPolicy {
    fn default() -> Self {
        Self::unsafened(relate_core::MAX_TRAVERSAL_DEPTH)
    }
}

pub(crate) use float16_gate::statement_uses_float16_coordinate_types;
/// The CIP graph-type trio's ADR-0371 preview-gate predicates (CIP-283
/// optional properties, CIP-262 default values, CIP-266 implied labels
/// identifying node element types): the AST-level half of the gates,
/// consulted by `parse_and_lower_statement_with_preview`. The
/// stored-state half (an `ADD` whose new identifying label a stored node
/// element type already implies) fails closed in the executor's
/// graph-type layer with the same authored error.
pub(crate) use graph_type_gate::statement_graph_type_gates;
pub(crate) use preview_detectors::{
    statement_uses_chronological_comparisons, statement_uses_gql_value,
    statement_uses_hybrid_search, statement_uses_path_construction,
    statement_uses_simple_path_mode,
};

/// Whether any clause of `stmt` — at any nesting depth, FOREACH bodies
/// included — satisfies `pred`. The one statement-wide existence walk the
/// preview-gate predicates ride, so each is a predicate rather than another
/// copy of the visited-flag scaffold.
pub(crate) fn statement_any_clause(
    stmt: &Statement,
    pred: impl Fn(&Clause) -> bool,
) -> Result<bool, EngineError> {
    statement_any_clause_node(stmt, |_, clause| pred(clause))
}

/// [`statement_any_clause`] with the statement node the clause belongs to,
/// for a predicate that must tell a FOREACH body ([`StmtRef::Body`]) apart
/// from an ordinary statement node.
pub(crate) fn statement_any_clause_node(
    stmt: &Statement,
    pred: impl Fn(StmtRef<'_>, &Clause) -> bool,
) -> Result<bool, EngineError> {
    statement_any_hit(
        stmt,
        |node| node.clauses().iter().any(|clause| pred(node, clause)),
        |_| false,
    )
}

/// Whether any expression of `stmt` — at any nesting depth — satisfies
/// `pred`. [`statement_any_clause`]'s expression half.
pub(crate) fn statement_any_expr(
    stmt: &Statement,
    pred: impl Fn(&Expr) -> bool,
) -> Result<bool, EngineError> {
    statement_any_hit(stmt, |_| false, pred)
}

/// The one early-exit existence scaffold the two halves above ride: walks
/// the statement tree and reports whether either probe fired — the
/// visited-flag mechanics (first hit wins; nothing walks past it) spelled
/// once instead of copied per half.
fn statement_any_hit(
    stmt: &Statement,
    on_statement: impl Fn(StmtRef<'_>) -> bool,
    on_expr: impl Fn(&Expr) -> bool,
) -> Result<bool, EngineError> {
    let found = std::cell::Cell::new(false);
    walk_statement_tree(
        stmt,
        &mut |node| {
            if !found.get() {
                found.set(on_statement(node));
            }
            Ok(())
        },
        &mut |_| Ok(()),
        &mut |expr| {
            if !found.get() {
                found.set(on_expr(expr));
            }
            Ok(())
        },
    )?;
    Ok(found.get())
}

// ---- ADR-0257 nesting-depth guard and whole-tree validation ----

use crate::ast::stmt_ref::StmtRef;
use crate::ast::tree::{walk_statement_tree, walk_statement_tree_with_operands};
/// ADR-0257: maximum statement/structural nesting depth accepted at the
/// lowering boundary. Every nested statement counts one level: `CALL { }`
/// bodies, CIP-135 `WHEN`/`ELSE` bodies, FOREACH bodies,
/// `EXISTS`/`COUNT`/`COLLECT` subquery bodies, and each link of a UNION or
/// NEXT chain. Expression nesting counts one level per expression node
/// along a walk (including per-hop postfix forms: `.key` property links,
/// subscripts/slices, map projections), and the expression count is
/// *cumulative* across expression-embedded subquery statement boundaries
/// (see `crate::ast::tree::walk_statement_tree_at`), so composed nesting — statement
/// depth combined with per-statement expression chains — cannot multiply
/// past what one native stack can lower. The value is single-sourced from
/// the parser (`relate_parser::MAX_NESTING_DEPTH`), which enforces the
/// same cap for the expression nesting it counts but builds postfix chains
/// iteratively, so this guard is the only accounting those hops ever get;
/// it also covers the structural recursion the parser lets through (and
/// acts as a second, independent enforcement point), so an over-nested
/// query is a typed error instead of a stack-overflow abort in the
/// recursive lowering/validation walkers (LABS-70).
pub use crate::ast::MAX_NESTING_DEPTH;

/// Reject a statement tree whose structural nesting exceeds
/// [`MAX_NESTING_DEPTH`]. The check is structural in the walker core: the
/// statement cap fires in `crate::ast::tree::walk_statement_tree_at` (before the
/// statement visitor, so the walk early-exits at the first over-deep
/// statement, bounding its own recursion at the limit + 1) and the
/// expression cap in `crate::ast::tree::walk_expr_at`, with the cumulative entry-depth
/// semantics documented on `crate::ast::tree::walk_statement_tree_at` — so a plain
/// whole-tree walk with no-op visitors *is* the depth guard.
/// [`validate_statement_tree`] runs this pass first, before its
/// per-statement battery; this standalone entry point remains for callers
/// that want the depth guard only.
pub fn validate_nesting_depth(stmt: &Statement) -> Result<(), EngineError> {
    walk_statement_tree(stmt, &mut |_| Ok(()), &mut |_| Ok(()), &mut |_| Ok(()))
}

/// LABS-709: the clause-ordered dynamic-operand rule over bindings and
/// parameters ([`dynamic::validate_scoped_operands`]). The operand's own
/// text is already checked by the whole-tree walk inside
/// [`validate_statement_tree`]; this pass adds the operands whose value is
/// statically known only from the surrounding clause scope or from a bound
/// parameter — both constants at admission, which is why Neo4j rejects a bad
/// one even on a zero-row `MATCH`. Scope-sensitive, so it runs per top-level
/// statement body; nested `CALL { }` / `FOREACH` bodies are reached by its
/// own walk.
pub(crate) fn validate_scoped_dynamic_operands(
    stmt: &Statement,
    params: &std::collections::BTreeMap<String, relate_core::Value>,
) -> Result<(), EngineError> {
    dynamic::validate_scoped_operands(stmt, params)
}

/// The clause-ordered typed-builtin-argument rule over bindings and
/// parameters ([`static_args::validate_scoped_static_arguments`]). The
/// argument's own text is already checked by the battery's env-less pass
/// ([`validate_static_call_types`]); this pass adds the arguments whose
/// kind is statically known only from the surrounding clause scope or
/// from a bound parameter — both constants at admission, which is why
/// the reference engine rejects them during semantic analysis, whatever
/// the row count. Scope-sensitive, so it runs per top-level statement
/// body; nested `CALL { }` / `FOREACH` bodies are reached by its own
/// walk.
pub(crate) fn validate_static_argument_types(
    stmt: &Statement,
    params: &std::collections::BTreeMap<String, relate_core::Value>,
) -> Result<(), EngineError> {
    static_args::validate_scoped_static_arguments(stmt, params)
}

/// The clause-ordered boolean-position rule over the same bindings
/// ([`boolean_scope::validate_scoped_boolean_positions`]): the boolean
/// positions whose operand a binding decides — a variable projected from
/// a statically-known expression, an `UNWIND`/`FOR` element, a
/// pattern-bound entity, a subquery export — which the reference engine
/// types during semantic analysis whatever the row count, and the
/// battery's env-less pass could not reach. Reads only the statement
/// text and its plan-cache placeholders (never a caller's parameter
/// values), so a cached plan's verdicts cannot flip between executions.
/// Scope-sensitive, so it runs per top-level statement body; nested
/// `CALL { }` / `FOREACH` bodies are reached by its own walk.
pub(crate) fn validate_scoped_boolean_positions(
    stmt: &Statement,
    preview: relate_core::PreviewFeatures,
) -> Result<(), EngineError> {
    boolean_scope::validate_scoped_boolean_positions(stmt, preview)
}

/// Run the ADR-0257 depth guard and then every scope-free semantic
/// validator on `stmt` *and* on every nested statement it contains (UNION
/// arms, NEXT stages, `CALL { }` / `WHEN` / `ELSE` bodies, FOREACH bodies,
/// and `EXISTS`/`COUNT`/`COLLECT` subquery bodies), so an over-nested query
/// is a typed error before lowering recurses and a rule violation cannot
/// hide inside nesting (LABS-70/LABS-81: `CALL { RETURN 1 LIMIT -1 }` used
/// to lower while its top-level equivalent was rejected).
///
/// Two cheap passes over the borrowed tree. Pass 1 is
/// [`validate_nesting_depth`] over the whole tree (cumulative entry-depth
/// semantics, early exit at the limit + 1). Pass 2 is the battery walk. The
/// split exists because the battery's statement visitor fires *before* its
/// own walk descends into that statement's expressions, and some battery
/// validators still walk expressions by hand — the grouping-key-aware
/// ORDER BY aggregation check (`aggregation::order_by::check_ob_agg_sub_exprs` /
/// `validate_ob_non_agg_part`), the list-comprehension aggregation check
/// (`aggregation::comprehension::check_list_comp_aggregation`), and the focused
/// static-types helpers (`page_bounds::expr_references_variables`,
/// `static_arithmetic::predicate_applies_arithmetic_to_var`, `expr_is_bare_var`,
/// `list_literal_all_non_numeric`) — with a descent keyed on grouping keys
/// and comprehension boundaries rather than plain child structure, so they
/// cannot ride the self-capping walker. Running the depth pass first means
/// each of them only ever runs on an expression tree already known to be
/// within [`MAX_NESTING_DEPTH`], and the guard's early exit means those
/// hand-recursion frames stack on zero live walk frames — the same
/// native-frame bound the historical depth-guard-first ordering gave.
///
/// The validator set applied per statement is deliberately limited to
/// validators whose checks are decided by the statement's own text:
/// clause-local rules (LIMIT/SKIP shape, static literal operator types,
/// duplicate column names, ORDER BY/list-comprehension aggregation,
/// relationship uniqueness, `$param` property-map shorthand placement),
/// per-body composition rules (USE placement, NEXT-chain admin commands,
/// UNION column shapes, SEARCH-clause rules, SHOW output uniqueness),
/// plus the EXISTS/COUNT body composition rules
/// ([`validate_expression_body`], the COUNT-subquery UNION shape rules
/// among them), which ride the walk's *expression* visitor — the one
/// place the battery can see which subquery kind a body belongs to
/// (`StmtRef` cannot tell a COUNT body from an EXISTS or COLLECT one, and
/// the rule set differs by kind). The
/// SEARCH inner-WHERE shape check runs at the lowering boundary instead
/// (`crate::search_filter`, the one grammar walk). Scope-tracking
/// validators (`validate_variable_types`, `validate_expression_constraints`,
/// `validate_aggregation_semantics`, `validate_show_column_names`, the SHOW
/// composability pair) need the enclosing body sequence — and, for a nested
/// body, the correlated outer bindings they cannot see — so they stay
/// top-level-only (FOREACH bodies, which share the enclosing scope, are
/// reached by `validate_variable_types`'s own recursion instead). Every
/// preview gate is off here: the lowering boundary passes the store's
/// resolved set.
pub fn validate_statement_tree(stmt: &Statement) -> Result<(), EngineError> {
    validate_statement_tree_with_policy(
        stmt,
        StatementPolicy::default(),
        ValidateOptions::default(),
    )
}

/// [`validate_statement_tree`] with the store's resolved traversal-depth
/// admission limit (LABS-610): every explicit hop bound in the statement
/// tree, at any nesting depth, is checked against `max_traversal_depth`.
pub fn validate_statement_tree_with_limits(
    stmt: &Statement,
    max_traversal_depth: u32,
) -> Result<(), EngineError> {
    validate_statement_tree_with_policy(
        stmt,
        StatementPolicy::unsafened(max_traversal_depth),
        ValidateOptions::default(),
    )
}

/// A statement body nested in a clause or an expression, by the rule set it
/// takes.
#[derive(Clone, Copy)]
enum NestedBody {
    CallSubquery,
    ConditionalArm,
    Expression(ExpressionBody),
    Collect,
}

/// The rules every nested body owns, named once — the one decision of which
/// apply where: 42I39's shortest-path mixing in every subquery body, the
/// EXISTS/COUNT composition rules ([`validate_expression_body`], COUNT's
/// UNION-shape rules among them), and the call-site rules at the
/// body's call site (a `CALL { … }` body or `WHEN`/`ELSE` arm at `Body`, an
/// `EXISTS`/`COUNT`/`COLLECT` body at `Expression`). A `WHEN`/`ELSE` arm is
/// a conditional's branch, not a subquery, so the subquery-body rules do
/// not apply to it.
///
/// The CALL clause arm, the conditional arm and the expression-subquery arm
/// all route through this. (A full fix would carry the body role on the
/// statement walk and apply the rules in `validate_statement_node`; this
/// narrower shape leaves the walk untouched while keeping one rule home.)
fn validate_nested_body(body: &Statement, kind: NestedBody) -> Result<(), EngineError> {
    let rules = kind.rules();
    if let Some(expression) = rules.expression {
        validate_expression_body(body, expression)
            .map_err(|error| error.located(body.clauses.last().and_then(|clause| clause.span())))?;
    }
    if rules.subquery {
        validate_shortest_path_mixing(body)?;
    }
    self::call_sites::validate_statement_call_sites(body, rules.site)
}

/// The rule set one nested-body kind takes — decided by one exhaustive
/// match ([`NestedBody::rules`]), so a new kind cannot be half-classified.
struct NestedBodyRules {
    /// The EXISTS/COUNT composition rules, for the kind that carries them.
    expression: Option<ExpressionBody>,
    /// A subquery's body (not a conditional's branch): 42I39's mixing rule.
    subquery: bool,
    /// The call site the body's call-site rules run at.
    site: CallSite,
}

impl NestedBody {
    fn rules(self) -> NestedBodyRules {
        let (expression, subquery, site) = match self {
            NestedBody::CallSubquery => (None, true, CallSite::Body),
            NestedBody::ConditionalArm => (None, false, CallSite::Body),
            NestedBody::Expression(expression) => (Some(expression), true, CallSite::Expression),
            NestedBody::Collect => (None, true, CallSite::Expression),
        };
        NestedBodyRules {
            expression,
            subquery,
            site,
        }
    }
}

/// Parse `query` and run one clause-battery checker over its top-level
/// clauses — the shared scaffold of the clause-rule tests (index hints,
/// match shape, …), so each test module's `validate` helper is one line.
#[cfg(test)]
pub(crate) fn parse_and_validate(
    query: &str,
    check: impl Fn(&[relate_parser::Clause]) -> Result<(), EngineError>,
) -> Result<(), String> {
    let stmt = relate_parser::parse(query).map_err(|error| error.to_string())?;
    check(&stmt.clauses).map_err(|error| error.to_string())
}

/// Parse `query` and run the production validation battery — the shared
/// scaffold of the end-to-end validation tests.
#[cfg(test)]
pub(crate) fn parse_and_validate_tree(query: &str) -> Result<(), String> {
    let stmt = relate_parser::parse(query).map_err(|error| error.to_string())?;
    validate_statement_tree(&stmt).map_err(|error| error.to_string())
}

/// The one implementation behind the entry points: the LABS-610
/// traversal-depth admission limit and the LABS-680 safe-mode shape rules
/// ride the same battery. Crate-internal (every caller is inside
/// `relate-front`); the historical public entries
/// (`validate_statement_tree`) remain the public surface. `options`
/// carries the store's resolved dialect: the boolean-position policy reads
/// its preview set to tell a gated name the admission gate will refuse
/// from an admitted one.
pub(crate) fn validate_statement_tree_with_policy(
    stmt: &Statement,
    policy: StatementPolicy,
    options: ValidateOptions,
) -> Result<(), EngineError> {
    // An `EXPLAIN` statement executes nothing, so the safe-mode shape rules
    // (which refuse shapes that *run* badly) do not apply to it; `PROFILE`
    // runs the statement and stays checked. The typed preamble decides, never
    // the statement's text.
    let policy = StatementPolicy {
        safe_mode: policy.safe_mode && stmt.preamble != PreambleMode::Explain,
        ..policy
    };
    validate_nesting_depth(stmt)?;
    // The CALL call-site rules apply to the top-level statement's parts here,
    // and to every nested body at its own site below: a `CALL { … }` body
    // and a `WHEN`/`ELSE` arm at `Body`, an `EXISTS`/`COUNT`/`COLLECT` body
    // at `Expression`.
    self::call_sites::validate_statement_call_sites(stmt, CallSite::of_statement(stmt))?;
    // LABS-709: constant dynamic property-key/label operands are rejected
    // here, before execution, so a bad constant cannot hide behind a
    // zero-row MATCH. The walk owns the operand positions and fires the
    // visit during the clause descent — after the statement battery above,
    // so the historical first-error precedence is unchanged.
    walk_statement_tree_with_operands(
        stmt,
        &mut |node| validate_statement_node(node, policy, options),
        // A subquery body is its own statement, so `validate_statement_node`
        // cannot tell it from a top-level one; the 42I39 mixing rule applies
        // only inside those bodies; separate top-level MATCH clauses stay
        // legal.
        &mut |clause| match clause {
            Clause::CallSubquery(csq) => {
                validate_nested_body(&csq.statement, NestedBody::CallSubquery)?;
                // A scoped `CALL (…) { … }` body is never a canonical
                // standalone SHOW/TERMINATE statement, so the composability
                // rules apply (live 2026.10: `CALL () { SHOW SETTINGS }` is
                // the 22N93 missing YIELD). A naked `CALL { … }` body keeps
                // the legacy leniency (`CALL { SHOW CONSTRAINTS }` runs).
                if matches!(
                    csq.scope,
                    relate_parser::CallScope::Vars(_) | relate_parser::CallScope::Wildcard
                ) {
                    show::validate_nested_show_composability(&csq.statement)
                } else {
                    Ok(())
                }
            }
            Clause::Conditional(conditional) => conditional
                .branches
                .iter()
                .map(|branch| &branch.body)
                .chain(conditional.else_body.as_ref())
                .try_for_each(|body| validate_nested_body(body, NestedBody::ConditionalArm)),
            _ => Ok(()),
        },
        &mut |expr| {
            validate_expr_traversal_bounds(expr, policy.max_traversal_depth)?;
            // The expression-embedded pattern shapes: a shortest-path
            // expression's own shape and its bound endpoints.
            validate_shortest_path_expr_shape(expr)?;
            // The expression half of the CREATE-only whole-map parameter
            // shorthand: a pattern an expression carries is a MATCH
            // pattern, so the shorthand rejects in it exactly as in a
            // MATCH clause's own pattern.
            validate_expr_param_property_shorthand(expr)?;
            // The expression-node half of the non-aggregating-position
            // policy (comprehension/quantifier/reduce slots): the walk
            // visits every expression of every clause at every depth, so a
            // CREATE/MERGE/SET/CALL position is covered without a second
            // clause enumeration.
            validate_expression_slots(expr)?;
            // The same body rule set the CALL arm applies: EXISTS and COUNT
            // carry the expression-body composition rules (COUNT alone the
            // UNION-shape pair), and every body gets the mixing check.
            match &expr.kind {
                ExprKind::CountSubquery(cs) => validate_nested_body(
                    &cs.statement,
                    NestedBody::Expression(ExpressionBody::Count),
                ),
                ExprKind::ExistsSubquery(cs) => validate_nested_body(
                    &cs.statement,
                    NestedBody::Expression(ExpressionBody::Exists),
                ),
                ExprKind::CollectSubquery(cs) => {
                    validate_nested_body(&cs.statement, NestedBody::Collect)
                }
                _ => Ok(()),
            }
        },
        &mut dynamic::validate_operand,
    )
}

/// The per-statement battery applied by [`validate_statement_tree`]; see its
/// doc comment for the inclusion rule. Order preserves the historical
/// top-level relative order of these passes. `stmt` is a borrowed
/// [`StmtRef`]: a real statement of the AST, or a FOREACH body's clause
/// list (which has no UNION/NEXT chain of its own, so the chain-aware
/// validators see `None` there exactly as they did for the synthetic
/// statement the walk used to fabricate). Chain links arrive as
/// [`StmtRef::UnionArm`]/[`StmtRef::NextStage`] so the chain-aware
/// validators run their whole-chain scan at the chain's head only — the
/// walk visits every link, and a non-head link's suffix re-scan was
/// redundant (and quadratic on long chains).
fn validate_statement_node(
    stmt: StmtRef<'_>,
    policy: StatementPolicy,
    options: ValidateOptions,
) -> Result<(), EngineError> {
    let clauses = stmt.clauses();
    validate_show_output_uniqueness(clauses)?;
    options_keys::validate_options_keys(clauses)?;
    validate_param_property_shorthand(clauses)?;
    // 42I58 (Cypher 25): a CREATE clause may not reference an entity it
    // creates from a property definition in the same clause. This battery
    // reaches nested bodies without their correlated outer bindings, so it
    // applies the conservative tier (only unambiguous declarations count
    // as created); the scope-tracking pass
    // (`validate_variable_types`) re-runs the rule with the exact enclosing
    // names at the top level and in `FOREACH` bodies. The bodies only this
    // battery reaches (`CALL { }`, UNION arms, `NEXT` stages) keep the
    // under-approximation ADR-0513 §Consequences records.
    validate_create_self_reference_conservative(clauses)?;
    validate_relationship_uniqueness(clauses)?;
    validate_order_by_aggregation(clauses)?;
    validate_projection_names(clauses)?;
    validate_use_placement(stmt)?;
    validate_next_no_admin_commands(stmt)?;
    validate_search_clauses(clauses)?;
    // The call-argument rules before the operator rules: semantic
    // analysis types an operand bottom-up, so a call's own arity or
    // argument rejection is the reference engine's first answer, ahead of
    // the boolean position the call's declared return then fails. Each
    // entry covers its rule's two expression sources — the VALUE
    // definitions and the clauses — in this one order, so the pairing is
    // the rules' own, never the battery's.
    validate_static_call_types(stmt, options.preview)?;
    validate_static_operator_types(stmt, options.preview)?;
    validate_limit_skip(clauses)?;
    validate_union_columns(stmt)?;
    validate_clause_slots(stmt)?;
    // LABS-610: appended so every historical validator keeps its
    // first-error precedence. The expression-embedded half (pattern
    // predicates, pattern comprehensions, `shortestPath()`) rides the
    // whole-tree walk's expression visitor instead.
    validate_traversal_bounds(clauses, policy.max_traversal_depth)?;
    // V1 harness wave: the MATCH-shape rules Neo4j rejects at compile time
    // (path-selector / REPEATABLE ELEMENTS / quantified path patterns).
    validate_match_shape(clauses)?;
    validate_index_hints(clauses)?;
    // 42N71: a statement body that is nothing but `USE` clauses is
    // incomplete (`RETURN EXISTS { USE neo4j }`, a bare `USE neo4j`).
    reject_use_only_statement(clauses)?;
    reject_misplaced_conclusion(clauses)?;
    // LABS-680 (ADR-0477): the safe-mode shape rules ride the same
    // per-statement battery, so every nested body — UNION arms, NEXT
    // stages, CALL/WHEN/ELSE/FOREACH bodies, and expression-embedded
    // subqueries — is checked. A no-op when safe mode is off.
    validate_statement_shape(clauses, policy.safe_mode)?;
    // Last, so a body violating two rules keeps the historical first error:
    // before this rule existed, the battery's earlier validators fired and
    // the RETURN-in-FOREACH rejection happened only at execution. A FOREACH
    // body arrives as the walk's borrowed `StmtRef::Body` (the only
    // clause-list body); a RETURN anywhere else is a projection.
    if let StmtRef::Body(foreach_clauses) = stmt {
        validate_foreach_body(foreach_clauses)?;
    }
    // CIP-156's no-`$any()` rule for SET/REMOVE label lists (live 2026.10:
    // a parse-time 42I06 rejection regardless of rows), appended after the
    // battery's documented last validator — the rule fired at execution
    // until REL8-2596's null-target payload skip made its per-row home
    // data-dependent.
    validate_set_remove_label_no_any(clauses)?;
    // The map-form SET source rule (live 2026.10: a plan-time 22NB1
    // rejection regardless of rows or target nullity), appended last so
    // every earlier validator keeps its first-error precedence.
    validate_set_map_sources(clauses)?;
    Ok(())
}

/// `RETURN` and `FINISH` conclude their query: only routing (`USE`) clauses
/// may follow one. The planner enforces the same rule on the lowered IR as a
/// backstop; checking it here reports it where the clause is written.
fn reject_misplaced_conclusion(clauses: &[Clause]) -> Result<(), EngineError> {
    for (index, clause) in clauses.iter().enumerate() {
        if !matches!(clause, Clause::Return(_) | Clause::Finish(_)) {
            continue;
        }
        if clauses[index + 1..]
            .iter()
            .all(|later| matches!(later, Clause::Use(_)))
        {
            continue;
        }
        return Err(EngineError::semantic(
            ErrorKind::InvalidClauseComposition,
            format!("{} must terminate its query", clause.keyword()),
        )
        .located(clause.span()));
    }
    Ok(())
}

/// 42N71 (incomplete query): a statement body consisting of nothing but
/// `USE` clauses cannot stand as a query (`RETURN EXISTS { USE neo4j }`, a
/// bare top-level `USE neo4j`). Neo4j's rule is that the query must conclude
/// with a RETURN, a FINISH, an update clause, a unit subquery call, or a
/// procedure call; a leading `USE` is legal, an only-`USE` body is not. The
/// EXISTS/COUNT/COLLECT- and CALL-subquery bodies all arrive here as their
/// own statement node, so one check covers every surface.
fn reject_use_only_statement(clauses: &[Clause]) -> Result<(), EngineError> {
    if let Some(last) = clauses.last() {
        if clauses
            .iter()
            .all(|clause| matches!(clause, Clause::Use(_)))
        {
            return Err(EngineError::semantic(
                ErrorKind::IncompleteQuery,
                format!(
                    "incomplete query: a query cannot conclude with {}; it must conclude with a RETURN clause, a FINISH clause, an update clause, a unit subquery call, or a procedure call",
                    last.keyword()
                ),
            )
            .located(last.span()));
        }
    }
    Ok(())
}

// Float literal overflow (a numeric literal whose text parses to +-infinity,
// e.g. `1.34E999`) is rejected at parse time in
// `relate-parser::parser::parse_primary` — see the `TokenType::Float`
// arm there. It must happen at parse time rather than in a validator: once a
// numeric literal has been folded into `ExprKind::Literal(LiteralValue::Float(
// f64::INFINITY))`, it is indistinguishable from the legitimate CIP-55
// `Infinity`/`Inf`/`NaN` keyword literals, which also evaluate to an
// infinite/NaN `Float` and must NOT be rejected.

/// Parse `query` and run the expression-constraints pass — the one
/// spelling both the `expressions` and `delete` test batteries call (the
/// pass's Delete arm dispatches into the `delete` concern module's
/// policy). The identifier names its pass so a third concern battery
/// extracted later has an unambiguous entry; `scope`'s own local helper
/// keeps its name (different pass, different return type).
#[cfg(test)]
pub(crate) fn parse_and_validate_expression_constraints(query: &str) -> Result<(), EngineError> {
    let stmt = relate_parser::parse(query).expect("parse");
    expressions::validate_expression_constraints(&stmt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_test_support::run_with_big_stack;

    #[test]
    fn the_use_only_rejection_names_the_concluding_clause() {
        // The 42N71 rejection derives the offending clause's keyword from
        // the one parser table instead of hand-writing it (the CALL half is
        // pinned beside the call-site rules).
        let stmt = relate_parser::parse("USE neo4j").unwrap();
        let err = reject_use_only_statement(&stmt.clauses).unwrap_err();
        assert!(
            err.to_string().contains("cannot conclude with USE"),
            "{err}"
        );
    }

    #[test]
    fn expression_chain_depth_is_counted_by_the_depth_guard() {
        // The parser's postfix loop counts no nesting depth for `.key`
        // property hops (or other per-hop forms), so the whole-tree walker
        // counts them instead: an over-cap chain is a typed depth error
        // from `validate_nesting_depth`, and a just-under-cap chain passes.
        // Big-stack threads as in the lower.rs ADR-0257 tests: even the
        // guard's own early-exit recursion (~500 levels) overflows the
        // default 2 MiB test-thread stack in debug builds.
        for (hops, want_err) in [(600usize, true), (499usize, false)] {
            run_with_big_stack(move || {
                let mut query = String::from("RETURN n");
                for _ in 0..hops {
                    query.push_str(".a");
                }
                let stmt = relate_parser::parse(&query).unwrap();
                let result = validate_nesting_depth(&stmt);
                if want_err {
                    let err = result.unwrap_err().to_string();
                    let expected = format!("maximum nesting depth of {MAX_NESTING_DEPTH} exceeded");
                    assert!(err.contains(&expected), "wrong error: {err}");
                } else {
                    result.unwrap();
                }
            });
        }
    }
}
