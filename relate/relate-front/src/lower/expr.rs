use super::*;

use relate_names::SmallName;

use relate_core::{temporal, Value};

/// Lowers a property access: the dynamic bracket form (`n[<expr>]`) to
/// `DynamicProperty`, the static `n.key` form to a property expression whose
/// key token is minted `Unresolved` for planning to resolve (ADR-0541).
pub(super) fn lower_property(p: &cl::PropertyAccess) -> Result<mdb::Expr> {
    let expr = lower_expr(&p.expr)?;
    Ok(match &p.key_expr {
        Some(key) => mdb::Expr::DynamicProperty {
            expr: Box::new(expr),
            key: Box::new(lower_expr(key)?),
        },
        None => mdb::Expr::property(expr, p.property.clone()),
    })
}

pub(super) fn map_exprs(xs: &[cl::Expr]) -> Result<Vec<mdb::Expr>> {
    xs.iter().map(lower_expr).collect()
}

/// CIP-214: `vector_distance`/`vector_norm` take a bare distance-metric
/// keyword (e.g. EUCLIDEAN) at the argument position the canonical
/// `crate::ast::collect::distance_metric_arg_index` table records; the keyword
/// parses as a variable reference. Resolve known metric names to the
/// typed `DistanceMetric` literal; anything else stays a `Variable` so
/// the binder rejects it with `UndefinedVariable` when it is not in
/// scope.
fn resolve_vector_metric_arg(lowered_name: &str, args: &mut [mdb::Expr]) {
    let Some(metric_index) = crate::ast::collect::distance_metric_arg_index(lowered_name) else {
        return;
    };
    if let Some(metric_arg) = args.get_mut(metric_index) {
        if let mdb::Expr::Variable(metric) = metric_arg {
            // The bare keyword parses as a variable; its text is read
            // through the IR name's text bridge.
            if let Some(metric) = metric.with_str(mdb::VectorMetric::from_name) {
                *metric_arg = mdb::Expr::DistanceMetric(metric);
            }
        }
    }
}

/// Lower a pattern comprehension to the collect subquery that is its
/// meaning (ADR-0685): `[(n)-[:R]->(m) WHERE p | f]` becomes
/// `collect { MATCH (n)-[:R]->(m) WHERE p RETURN f }` — the projection
/// unaliased, since the collector reads the body's single column and
/// discards its name. The body and the name its path variable shadows are
/// built together, so the two cannot be derived apart. The body is
/// synthesized after the validation battery has read the comprehension
/// form — one MATCH carrying the pattern with its path variable attached,
/// one RETURN of the projection. Outer variables import and join (a
/// pattern element an outer variable names is bound to that value);
/// variables new to the pattern bind inside; no match is the
/// empty list. The nested engine plans and bounds the body exactly as a
/// user-written `collect { … }` (ADR-0685), so the comprehension inherits
/// its planning and its admission instead of a materializing eval walk.
fn lower_pattern_comprehension_body(
    p: &cl::PatternComprehensionExpr,
) -> Result<(mdb::Query, Option<SmallName>)> {
    let mut pattern = p.pattern.clone();
    // The path variable the pattern binds is the name the body shadows —
    // one value, handed to both ends.
    let path_shadow = p.path_variable.clone().or(pattern.variable.clone());
    pattern.variable = path_shadow.clone();
    let statement = cl::Statement {
        clauses: vec![
            cl::Clause::Match(cl::MatchClause {
                optional: false,
                // Spelled, not `Default::default()`: the existence
                // rewrite's recognizer (`lower/existence.rs`) reads this
                // same spelling, so writer and reader share one fact.
                match_mode: cl::MatchMode::DifferentRelationships,
                pattern: vec![pattern],
                using_scan: Vec::new(),
                using_index: Vec::new(),
                using_join: Vec::new(),
                where_expr: p.where_expr.clone(),
                search: None,
            }),
            cl::Clause::Return(cl::ReturnClause {
                group_by: None,
                distinct: false,
                items: vec![cl::ReturnItem {
                    expr: p.map_expr.clone(),
                    alias: None,
                    all: false,
                    source_text: None,
                }],
                order_by: Vec::new(),
                skip: None,
                limit: None,
            }),
        ],
        ..Default::default()
    };
    Ok((super::lower_statement_impl(&statement)?, path_shadow))
}

/// The IR name for a parsed function call: the alias table's lowered
/// spelling (aggregate display, CIP-128; scalar rename, CIP-245), or the
/// parsed spelling when the name is not an alias.
fn lower_function_name(f: &cl::FunctionCallExpr, lowered_name: &str) -> SmallName {
    crate::agg::lowered_alias_name(lowered_name)
        .map_or_else(|| f.name.clone(), SmallName::from_name)
}

/// A lowered expression that is entirely a literal — scalars, and lists
/// and maps of literals — as the runtime value it denotes. `None` means
/// the expression names anything else (a variable, a parameter, a call),
/// which is a fold decline, never an error: the unfolded expression keeps
/// its per-evaluation semantics.
pub(super) fn literal_value(e: &mdb::Expr) -> Option<Value> {
    match e {
        mdb::Expr::Null => Some(Value::Null),
        mdb::Expr::Bool(b) => Some(Value::Bool(*b)),
        mdb::Expr::Int(i) => Some(Value::Int(*i)),
        mdb::Expr::Float(f) => Some(Value::Float(*f)),
        mdb::Expr::String(s) => Some(Value::String(s.as_str().into())),
        mdb::Expr::List(xs) => {
            Value::checked_list(xs.iter().map(literal_value).collect::<Option<Vec<_>>>()?).ok()
        }
        mdb::Expr::Map(pairs) => {
            let m = pairs
                .iter()
                .map(|(k, v)| Some((k.clone(), literal_value(v)?)))
                .collect::<Option<std::collections::BTreeMap<String, Value>>>()?;
            Value::checked_map(m).ok()
        }
        _ => None,
    }
}

/// Fold a temporal constructor call over all-literal arguments into the
/// value it always constructs (`date("1990-01-01")` parses once at
/// lowering time, never per row). Only the successful temporal fold: a
/// construction error stays a call, so it keeps raising at evaluation
/// exactly where and when the unfolded engine would, and a null argument
/// (which constructs null) stays a call too.
fn fold_temporal_call(name: &SmallName, distinct: bool, args: &[mdb::Expr]) -> Option<mdb::Expr> {
    if distinct || args.is_empty() || !name.with_str(temporal::is_constructor) {
        return None;
    }
    let vals = args.iter().map(literal_value).collect::<Option<Vec<_>>>()?;
    // The clock-reading map form (`date({timezone: 'UTC'})`) samples the
    // clock: folding it would bake the lowering-time instant — read without
    // a statement clock pin — into the plan, and a reused plan would keep
    // returning it. It stays a call, evaluated per statement.
    if vals.iter().any(temporal::samples_clock) {
        return None;
    }
    let folded = name
        .with_str(|text| temporal::construct_named(text, &vals))
        .ok()?;

    matches!(folded, Value::Temporal(_)).then_some(mdb::Expr::RuntimeValue(folded))
}

pub fn lower_expr(e: &cl::Expr) -> Result<mdb::Expr> {
    Ok(match e {
        cl::Expr::Literal(cl::LiteralValue::Null) => mdb::Expr::Null,
        cl::Expr::Literal(cl::LiteralValue::Bool(b)) => mdb::Expr::Bool(*b),
        cl::Expr::Literal(cl::LiteralValue::Integer(i)) => mdb::Expr::Int(*i),
        cl::Expr::Literal(cl::LiteralValue::Float(f)) => mdb::Expr::Float(*f),
        cl::Expr::Literal(cl::LiteralValue::String(s)) => mdb::Expr::String(s.clone()),
        // CIP-261: lower to the internal `string.interp` function. Literal
        // text parts become String args and embeds their own expressions;
        // an embedded string literal renders identically to its text, so
        // the two arg shapes cannot diverge in output.
        cl::Expr::StringInterp(parts) => {
            let mut args = Vec::with_capacity(parts.len());
            for p in parts {
                match p {
                    cl::InterpPart::Text(t) => args.push(mdb::Expr::String(t.clone())),
                    cl::InterpPart::Interp(e) => args.push(lower_expr(e)?),
                }
            }
            mdb::Expr::Function {
                name: "string.interp".into(),
                distinct: false,
                args,
            }
        }
        cl::Expr::List(xs) => mdb::Expr::List(map_exprs(xs)?),
        cl::Expr::PathConstruct(xs) => mdb::Expr::PathConstruct {
            elements: map_exprs(xs)?,
        },
        cl::Expr::Map(pairs) => mdb::Expr::Map(
            pairs
                .iter()
                .map(|p| {
                    // Map-bridge feed: IR map keys are value-domain keys
                    // (runtime `Value::Map`), so the text renders once here.
                    Ok((p.key.to_string(), lower_expr(&p.value)?))
                })
                .collect::<Result<Vec<_>>>()?,
        ),
        cl::Expr::Variable(v) => mdb::Expr::Variable(v.clone()),
        cl::Expr::Parameter(p) => mdb::Expr::Parameter(p.clone()),
        // The canonical `?` marker for a whole-map OPTIONS value is never
        // lowered: it is introduced only when an `$param` map is resolved
        // into literal option entries, and no expression-lowering path reads
        // those entries.
        cl::Expr::OptionValuePlaceholder => {
            return Err(relate_core::Error::internal(
                "the OPTIONS placeholder has no expression lowering",
            ))
        }
        cl::Expr::Property(p) => lower_property(p)?,
        cl::Expr::FunctionCall(f) => {
            let mut args = map_exprs(&f.args)?;
            let lowered_name = f.name.with_str(str::to_ascii_lowercase);
            resolve_vector_metric_arg(&lowered_name, &mut args);
            let name = lower_function_name(f, &lowered_name);
            fold_temporal_call(&name, f.distinct, &args).unwrap_or(mdb::Expr::Function {
                name,
                distinct: f.distinct,
                args,
            })
        }
        cl::Expr::Binary(b) => binary_expr(b)?,
        cl::Expr::Unary(u) => mdb::Expr::Unary {
            op: unary_op(u.op)?,
            expr: Box::new(lower_expr(&u.expr)?),
        },
        cl::Expr::Comparison(c) => super::existence::comparison_expr(
            cmp_op(c.op)?,
            lower_expr(&c.left)?,
            lower_expr(&c.right)?,
        ),
        cl::Expr::In(i) => mdb::Expr::Binary {
            op: mdb::BinaryOp::In,
            left: Box::new(lower_expr(&i.expr)?),
            right: Box::new(lower_expr(&i.list)?),
        },
        cl::Expr::IsNull(n) => mdb::Expr::Unary {
            op: if n.negated {
                mdb::UnaryOp::IsNotNull
            } else {
                mdb::UnaryOp::IsNull
            },
            expr: Box::new(lower_expr(&n.expr)?),
        },
        cl::Expr::ChronologicalCompare(c) => mdb::Expr::ChronoCompare {
            left: Box::new(lower_expr(&c.left)?),
            op: match c.op {
                cl::ChronologicalOp::Before => mdb::ChronoOp::Before,
                cl::ChronologicalOp::After => mdb::ChronoOp::After,
                cl::ChronologicalOp::SameInstant => mdb::ChronoOp::SameInstant,
                cl::ChronologicalOp::SameRepresentation => mdb::ChronoOp::SameRepresentation,
            },
            right: Box::new(lower_expr(&c.right)?),
            negated: c.negated,
        },
        cl::Expr::StringMatch(s) => mdb::Expr::Binary {
            op: match s.op {
                "STARTS WITH" => mdb::BinaryOp::StartsWith,
                "ENDS WITH" => mdb::BinaryOp::EndsWith,
                "CONTAINS" => mdb::BinaryOp::Contains,
                _ => return Err(nyi(&format!("string match {}", s.op))),
            },
            left: Box::new(lower_expr(&s.left)?),
            right: Box::new(lower_expr(&s.right)?),
        },
        cl::Expr::CountStar => mdb::Expr::CountStar,
        cl::Expr::Star => mdb::Expr::Star,
        cl::Expr::Case(c) => mdb::Expr::Case {
            when_then: c
                .whens
                .iter()
                .map(|w| Ok((lower_expr(&w.condition)?, lower_expr(&w.result)?)))
                .collect::<Result<Vec<_>>>()?,
            else_expr: lower_boxed(c.else_expr.as_ref(), lower_expr)?,
        },
        cl::Expr::ExistsSubquery(s) => mdb::Expr::ExistsSubquery {
            query: lower_statement_impl(&s.statement)?,
        },
        cl::Expr::ListComprehension(l) => mdb::Expr::ListComp {
            ident: l.variable.clone(),
            list: Box::new(lower_expr(&l.list_expr)?),
            predicate: lower_boxed(l.where_expr.as_ref(), lower_expr)?,
            projection: Box::new(match &l.map_expr {
                Some(m) => lower_expr(m)?,
                None => mdb::Expr::Variable(l.variable.clone()),
            }),
        },
        cl::Expr::MapComprehension(mc) => mdb::Expr::MapComp {
            key_ident: mc.key_var.clone(),
            value_ident: mc.value_var.clone(),
            source: Box::new(lower_expr(&mc.source_expr)?),
            predicate: lower_boxed(mc.where_expr.as_ref(), lower_expr)?,
            key_expr: Box::new(lower_expr(&mc.key_expr)?),
            value_expr: Box::new(lower_expr(&mc.value_expr)?),
        },
        cl::Expr::PatternComprehension(p) => {
            // The body and its shadowed path variable come from the one
            // builder; the shadow is an assignment, not a join
            // (ADR-0685), so neither the planner's nested scope nor the
            // executor's seed imports it, and every reference resolves
            // to the body's own path.
            let (query, path_shadow) = lower_pattern_comprehension_body(p)?;
            mdb::Expr::CollectSubquery { query, path_shadow }
        }
        cl::Expr::ShortestPath(s) => mdb::Expr::ShortestPath {
            all: s.all,
            path: lower_shortest_expr_path(s)?,
        },
        cl::Expr::Subscript(s) => {
            if s.slice {
                mdb::Expr::Slice {
                    expr: Box::new(lower_expr(&s.expr)?),
                    start: lower_boxed(s.from.as_ref(), lower_expr)?,
                    end: lower_boxed(s.to.as_ref(), lower_expr)?,
                }
            } else {
                mdb::Expr::Subscript {
                    expr: Box::new(lower_expr(&s.expr)?),
                    index: Box::new(lower_expr(
                        s.index.as_ref().ok_or_else(|| nyi("empty subscript"))?,
                    )?),
                }
            }
        }
        cl::Expr::Quantifier(q) => mdb::Expr::Quantifier {
            kind: match q.quantifier.to_ascii_lowercase().as_str() {
                "all" => mdb::QuantifierKind::All,
                "any" => mdb::QuantifierKind::Any,
                "none" => mdb::QuantifierKind::None,
                "single" => mdb::QuantifierKind::Single,
                _ => return Err(nyi(&format!("quantifier {}", q.quantifier))),
            },
            ident: q.variable.clone(),
            list: Box::new(lower_expr(&q.list)?),
            predicate: Box::new(match &q.predicate {
                Some(p) => lower_expr(p)?,
                None => mdb::Expr::Bool(true),
            }),
        },
        cl::Expr::HasLabel(h) => {
            let check = mdb::Expr::LabelPredicate {
                expr: Box::new(lower_expr(&h.expr)?),
                label_expr: lower_label_expr(&h.label_expr)?,
                strict: true,
            };
            if h.negated {
                mdb::Expr::Unary {
                    op: mdb::UnaryOp::Not,
                    expr: Box::new(check),
                }
            } else {
                check
            }
        }
        cl::Expr::Paren(inner) => lower_expr(inner)?,
        cl::Expr::PatternPredicate(p) => {
            let path = lower_path(&p.pattern)?;
            if path.rels.is_empty() {
                return Err(Error::syntax(
                    "InvalidArgumentType: a pattern predicate requires a relationship",
                ));
            }
            mdb::Expr::PatternPred { path }
        }
        cl::Expr::CountSubquery(s) => mdb::Expr::CountSubquery {
            query: lower_statement_impl(&s.statement)?,
        },
        cl::Expr::CollectSubquery(s) => mdb::Expr::CollectSubquery {
            query: lower_statement_impl(&s.statement)?,
            // A user-written `collect { … }` shadows nothing: rebinding
            // an outer name in its body is the ordinary
            // `VariableAlreadyBound` rejection.
            path_shadow: None,
        },
        cl::Expr::Reduce(r) => mdb::Expr::Reduce {
            accumulator: r.accumulator.clone(),
            initial: Box::new(lower_expr(&r.init_expr)?),
            ident: r.variable.clone(),
            list: Box::new(lower_expr(&r.list_expr)?),
            expression: Box::new(lower_expr(&r.expression)?),
        },
        cl::Expr::AllReduce(r) => mdb::Expr::AllReduce {
            accumulator: r.accumulator.clone(),
            initial: Box::new(lower_expr(&r.init_expr)?),
            ident: r.variable.clone(),
            list: Box::new(lower_expr(&r.list_expr)?),
            expression: Box::new(lower_expr(&r.expression)?),
            predicate: Box::new(lower_expr(&r.predicate)?),
        },
        cl::Expr::IsType(t) => mdb::Expr::IsType {
            expr: Box::new(lower_expr(&t.expr)?),
            type_expr: lower_type_expr(&t.type_expr),
            negated: t.negated,
        },
        cl::Expr::IsNormalized(n) => mdb::Expr::IsNormalized {
            expr: Box::new(lower_expr(&n.expr)?),
            form: n.form.clone(),
            negated: n.negated,
        },
        cl::Expr::MapProjection(projection) => mdb::Expr::MapProjection {
            expr: Box::new(lower_expr(&projection.expr)?),
            items: projection
                .items
                .iter()
                .map(|item| {
                    Ok(match item {
                        cl::MapProjectionItem::KeyValue(key, value) => {
                            mdb::MapProjectionItem::KeyValue {
                                key: key.clone(),
                                value: lower_expr(value)?,
                            }
                        }
                        cl::MapProjectionItem::Property(key) => {
                            mdb::MapProjectionItem::Property { key: key.clone() }
                        }
                        cl::MapProjectionItem::Variable(name) => {
                            mdb::MapProjectionItem::Variable { name: name.clone() }
                        }
                        cl::MapProjectionItem::AllProperties => {
                            mdb::MapProjectionItem::AllProperties
                        }
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        },
    })
}

pub(super) fn lower_label_expr(e: &cl::LabelExpr) -> Result<mdb::LabelExpr> {
    Ok(match e {
        cl::LabelExpr::Label(name) => mdb::LabelExpr::Label(name.clone()),
        cl::LabelExpr::Wildcard => mdb::LabelExpr::Wildcard,
        cl::LabelExpr::Dynamic(d) => mdb::LabelExpr::Dynamic {
            expr: Box::new(lower_expr(&d.expr)?),
            quantifier: match d.quantifier {
                cl::DynamicLabelQuantifier::Default => mdb::DynamicLabelQuantifier::Default,
                cl::DynamicLabelQuantifier::All => mdb::DynamicLabelQuantifier::All,
                cl::DynamicLabelQuantifier::Any => mdb::DynamicLabelQuantifier::Any,
            },
        },
        cl::LabelExpr::Not(inner) => mdb::LabelExpr::Not(Box::new(lower_label_expr(inner)?)),
        cl::LabelExpr::And(items) => {
            mdb::LabelExpr::And(items.iter().map(lower_label_expr).collect::<Result<_>>()?)
        }
        cl::LabelExpr::Or(items) => {
            mdb::LabelExpr::Or(items.iter().map(lower_label_expr).collect::<Result<_>>()?)
        }
    })
}

/// Lower a parser-AST `TypeExpr` to the planner-IR `TypeExpr` (the
/// executor's type currency — e.g. re-parsed constraint type strings fed to
/// `value_matches_type`).
pub fn lower_type_expr(t: &cl::TypeExpr) -> mdb::TypeExpr {
    match t {
        cl::TypeExpr::Predefined { kind, not_null } => mdb::TypeExpr::Predefined {
            kind: match kind {
                cl::PredefinedKind::Nothing => mdb::PredefinedType::Nothing,
                cl::PredefinedKind::Null => mdb::PredefinedType::Null,
                cl::PredefinedKind::Any => mdb::PredefinedType::Any,
                cl::PredefinedKind::Boolean => mdb::PredefinedType::Boolean,
                cl::PredefinedKind::String => mdb::PredefinedType::String,
                cl::PredefinedKind::Integer => mdb::PredefinedType::Integer,
                cl::PredefinedKind::Float => mdb::PredefinedType::Float,
                cl::PredefinedKind::Date => mdb::PredefinedType::Date,
                cl::PredefinedKind::Duration => mdb::PredefinedType::Duration,
                cl::PredefinedKind::Point => mdb::PredefinedType::Point,
                cl::PredefinedKind::LocalTime => mdb::PredefinedType::LocalTime,
                cl::PredefinedKind::ZonedTime => mdb::PredefinedType::ZonedTime,
                cl::PredefinedKind::LocalDateTime => mdb::PredefinedType::LocalDateTime,
                cl::PredefinedKind::ZonedDateTime => mdb::PredefinedType::ZonedDateTime,
                cl::PredefinedKind::Node => mdb::PredefinedType::Node,
                cl::PredefinedKind::Relationship => mdb::PredefinedType::Relationship,
                cl::PredefinedKind::Path => mdb::PredefinedType::Path,
                cl::PredefinedKind::Map => mdb::PredefinedType::Map,
                cl::PredefinedKind::Uuid => mdb::PredefinedType::Uuid,
            },
            not_null: *not_null,
        },
        cl::TypeExpr::List { element, not_null } => mdb::TypeExpr::List {
            element: Box::new(lower_type_expr(element)),
            not_null: *not_null,
        },
        cl::TypeExpr::PropertyValue { not_null } => mdb::TypeExpr::PropertyValue {
            not_null: *not_null,
        },
        cl::TypeExpr::Union(items) => {
            mdb::TypeExpr::Union(items.iter().map(lower_type_expr).collect())
        }
        cl::TypeExpr::Vector {
            coord,
            dimension,
            not_null,
        } => mdb::TypeExpr::Vector {
            coord: coord.map(|c| c.canonical_name().to_string()),
            dimension: *dimension,
            not_null: *not_null,
        },
    }
}

/// The top-level `AND` conjuncts of a boolean expression, flattened
/// left-recursively and paren-transparent — the one spelling every
/// AND-splitting reader of the parser AST calls (the SEARCH inner-WHERE
/// grammar walk and the outer WHERE's window split alike, ADR-0678): a
/// conjunct is either a top-level `AND` (both halves recurse) or the
/// whole term, read through [`unparen`](crate::ast::tree::unparen) first
/// so `(a AND s)` splits exactly like its paren-free spelling — the
/// engine's WHERE evaluation is paren-transparent, and the two
/// AND-splitting consumers must not diverge from it. Non-`AND`
/// connectives stay whole. Beside [`bin_op`], the operator vocabulary it
/// reads.
pub(super) fn flatten_and<'a>(expr: &'a cl::Expr, out: &mut Vec<&'a cl::Expr>) {
    let expr = crate::ast::tree::unparen(expr);
    if let cl::Expr::Binary(b) = expr {
        if matches!(bin_op(b.op), Ok(mdb::BinaryOp::And)) {
            flatten_and(&b.left, out);
            flatten_and(&b.right, out);
            return;
        }
    }
    out.push(expr);
}

pub(super) fn bin_op(op: &str) -> Result<mdb::BinaryOp> {
    Ok(match op {
        "OR" => mdb::BinaryOp::Or,
        "XOR" => mdb::BinaryOp::Xor,
        "AND" => mdb::BinaryOp::And,
        "+" => mdb::BinaryOp::Add,
        "-" => mdb::BinaryOp::Sub,
        "*" => mdb::BinaryOp::Mul,
        "/" => mdb::BinaryOp::Div,
        "%" => mdb::BinaryOp::Mod,
        "^" => mdb::BinaryOp::Pow,
        "||" => mdb::BinaryOp::Concat,
        _ => return Err(nyi(&format!("binary op {op}"))),
    })
}

pub(super) fn cmp_op(op: &str) -> Result<mdb::BinaryOp> {
    Ok(match op {
        "=" => mdb::BinaryOp::Eq,
        "<>" => mdb::BinaryOp::Neq,
        "<" => mdb::BinaryOp::Lt,
        ">" => mdb::BinaryOp::Gt,
        "<=" => mdb::BinaryOp::Lte,
        ">=" => mdb::BinaryOp::Gte,
        "=~" => mdb::BinaryOp::Regex,
        _ => return Err(nyi(&format!("comparison {op}"))),
    })
}

pub(super) fn unary_op(op: &str) -> Result<mdb::UnaryOp> {
    Ok(match op {
        "NOT" => mdb::UnaryOp::Not,
        "+" => mdb::UnaryOp::Plus,
        "-" => mdb::UnaryOp::Minus,
        _ => return Err(nyi(&format!("unary op {op}"))),
    })
}

/// A boolean connective lowers both operands unconditionally — including
/// one that is an absorbing boolean constant (`x OR true`, `x AND
/// false`): live Neo4j still resolves the other operand's variables in
/// that shape (`true OR zz` raises `Variable 'zz' not defined`), so
/// folding the dead operand away here, before the planner's variable
/// resolution ever sees it, would silently accept what live rejects.
/// [`mdb::BinaryOp::absorbing_constant`] reads the same shape after
/// lowering: the planner uses it to exempt a statically non-boolean dead
/// operand from the static-type rule (ADR-0511), and the executor uses it
/// to skip evaluating the dead operand's value, so neither needs a fold
/// here.
fn binary_expr(b: &cl::BinaryExpr) -> Result<mdb::Expr> {
    Ok(mdb::Expr::Binary {
        op: bin_op(b.op)?,
        left: Box::new(lower_expr(&b.left)?),
        right: Box::new(lower_expr(&b.right)?),
    })
}
