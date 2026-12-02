//! The plan-cache hit veto's value-dependent classes (ADR-0651's ledger;
//! the facade's admission calls [`plan_has_bound_value_dependent_site`]
//! on every cache hit): the classes of statement validity that turn on
//! the parameter *values* in a way the template text does not capture, so
//! a hit under different values must fall to an uncached compile — which
//! re-derives the class under those parameters and reports the compile
//! error itself. Three classes, one classifier each, all run under the
//! one installed auto-literal guard:
//!
//! - the bound float/integer site (LABS-1120): a slice bound or list
//!   index the original literal rejects at plan time;
//! - the UNWIND/FOR element binding (REL8-2618): an alias whose source
//!   values classify its elements, reaching a position whose answer
//!   flips with the classification — a map-read, a rejected-kinds
//!   builtin, a var-length relationship reuse;
//! - the typed-builtin argument (REL8-2835): a call argument relate-core's
//!   static input table refuses under the values — the argument itself a
//!   parameter, or a variable whose kind the values decide.
//!
//! The last two read ONE pinned-scope walk ([`collect_value_pins`]): one
//! pass over the plan's clauses collecting every alias whose kind the
//! values decide, each pin carrying BOTH payload derivations — the
//! [`Binding`] the property-access and rejected-kinds rules pin, and the
//! [`StaticArgKind`] the typed-builtin-argument rule pins — so the two
//! name-scoped models cannot drift (F-1-3/F-1-4/F-1-5's consolidation:
//! the two payload policies differ on purpose, recorded at the
//! derivations). The scalar placeholders are typed in the template key
//! itself (`$__AUTO_INT_0__`), and a call-argument literal never
//! extracts, so the surviving value-decided shapes are exactly a LIST
//! placeholder's elements, a caller's own parameters, and the aliases
//! projected from either — and, through the shared operator table
//! (relate-core's, the one both the front's operand typing and this
//! module's pin-model fold read), a constant expression over any of
//! them. Each pin also carries the binding event's
//! provenance — an UNWIND/FOR source rides a WITH/LET pass-through
//! whole, so the var-length reuse gate reads a projected alias exactly
//! as it reads the UNWIND alias — and a re-bind with no decided fact
//! pins nothing, so an earlier decided pin is never masked: the
//! push-only dialect of the front's clear-on-undecided rule.
//!
//! A user parameter never resolves as an auto literal, so the common
//! parameterized UNWIND keeps its hits. Matching is name-scoped, not
//! scope-scoped: the pins are one flat list over every part, stage and
//! nested body, and a same-spelled alias in a sibling scope collides. A
//! collision over-vetoes into an uncached compile (a wasted compile, the
//! safe direction); an under-veto would serve a plan the cold compile
//! rejects, which is the bug this gate exists to prevent.

use std::collections::BTreeMap;

use relate_core::{LiteralValueKind, StaticArgKind, Value};
use relate_ir::{BinaryOp, Clause, Expr, UnaryOp};
use relate_names::SmallName;

use crate::binding::Binding;
use crate::plan::{plan_any_expr, walk_plan_clauses, LogicalPlan};

/// Whether `plan`'s validity turns on the parameter values in a way the
/// template text does not capture — the one hit-veto verb the facade's
/// admission calls. The auto-literal guard installs once; each class
/// classifier runs under it. A hit answering `true` is vetoed into an
/// uncached compile, which re-derives the class under these parameters
/// and reports the compile error itself.
pub fn plan_has_bound_value_dependent_site(
    plan: &LogicalPlan,
    params: &BTreeMap<String, Value>,
) -> bool {
    let _auto = relate_core::AutoLiteralGuard::install(params);
    let pins = collect_value_pins(plan, params);
    plan_has_bound_float_integer_site(plan)
        || plan_has_bound_unwind_element_access(plan, &pins)
        || plan_has_bound_typed_argument(plan, &pins, params)
}

/// Whether executing `plan` with these parameters would accept a float
/// where the original literal is rejected at plan time (a slice bound or
/// a list index). Runs under the caller's auto-literal guard
/// ([`plan_has_bound_value_dependent_site`]).
fn plan_has_bound_float_integer_site(plan: &LogicalPlan) -> bool {
    plan_any_expr(plan, &mut |expr| {
        crate::literal::float_integer_site(expr).is_some()
    })
}

/// One name whose kind the statement's values decide — the one
/// pinned-scope walk's entry, carrying both payload derivations the
/// value-dependent classifiers read and the binding event's provenance.
#[derive(Clone, Debug)]
struct ValuePin {
    name: SmallName,
    /// The property-access and rejected-kinds rules' derivation
    /// ([`Binding::of_list_elements`] for a resolved list's elements,
    /// `Binding::Value` where that rule constrains nothing).
    binding: Binding,
    /// The typed-builtin-argument rule's derivation: the alias's
    /// statically-known argument kind (`None`: undecided, the runtime's).
    arg_kind: Option<StaticArgKind>,
    /// The binding event's provenance — an UNWIND/FOR source's resolved
    /// list (the var-length reuse gate's only input: a projected
    /// parameter never trips it, keeping the common parameterized
    /// statements' hits) or a WITH/LET projection. A pass-through item
    /// hands the incoming pin's provenance on, so the gate reads a
    /// projected alias exactly as it reads the alias itself.
    source: PinSource,
}

/// A pin's provenance — which binding event produced it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PinSource {
    /// An UNWIND/FOR source's resolved list — carried on by a WITH/LET
    /// item that passes the alias through unchanged.
    UnwindSource,
    /// A WITH/LET item resolved from a value — a placeholder, a
    /// parameter, a literal; never a bare pass-through.
    Projection,
}

/// The one pinned-scope walk: every alias whose kind the statement's
/// values decide, collected by one pass over the plan's clauses — an
/// UNWIND/FOR source's elements, a WITH/LET or RETURN item projected
/// from a parameter, a placeholder or a pinned alias (the
/// incoming-scope snapshot rule: items read the INCOMING pins, never an
/// earlier item of the same projection; a RETURN's items are the same
/// value-decided bindings a WITH's are — a nested body's terminal
/// RETURN exports them, a top-level terminal one's pins are inert) —
/// plus every name a pattern binds as a list (the var-length reuse
/// gate's input). Pins are appended, never removed — and a re-bind
/// with no decided fact (both payloads undecided) pins nothing, so the
/// earlier decided pin stays the name's last: undecided never masks
/// decided, the push-only dialect of the front's clear-on-undecided
/// rule. The reads follow the same safety direction — the
/// pass-through and the property/kind gates read the LAST or ANY
/// decided entry by name, the typed-builtin-argument rule every
/// decided kind the name carries — a collision over-vetoes into one
/// uncached compile (a wasted compile, the safe direction); a mask
/// would serve a plan the cold compile rejects, which is the bug this
/// gate exists to prevent.
fn collect_value_pins(plan: &LogicalPlan, params: &BTreeMap<String, Value>) -> Pins {
    let mut pins: Vec<ValuePin> = Vec::new();
    let mut varlen_reused: Vec<SmallName> = Vec::new();
    walk_plan_clauses(plan, &mut |clause| match clause {
        Clause::Unwind { expression, alias } => {
            // Only a statically-resolved list pins — a caller parameter
            // never resolves as an auto literal, so the common
            // parameterized UNWIND keeps its hits. Any other source the
            // twin's `unwind_payload` resolves to a decorated list pins
            // the same way — a list literal whose items are the
            // caller's parameters, a pinned alias carrying a decorated
            // list, a call's declared list return — each uniform
            // element kind pinning the alias with an inert `Binding`:
            // the cold compile keeps the property rules the runtime's
            // for a value-driven source, so the pinned kind is the
            // typed-argument rule's alone.
            if let Some(Value::List(items)) = crate::literal::static_arg_value(expression) {
                // The alias's argument kind is the list's uniform element
                // kind; its Binding is the element classification the
                // property rule reads.
                let arg_kind = match StaticArgKind::of_list_items(&items) {
                    StaticArgKind::List(Some(element)) => Some(*element),
                    _ => None,
                };
                pins.push(ValuePin {
                    name: alias.clone(),
                    binding: Binding::of_list_elements(&items),
                    arg_kind,
                    source: PinSource::UnwindSource,
                });
            } else {
                for kind in pinned_arg_kinds(expression, &pins, params) {
                    if let StaticArgKind::List(Some(element)) = kind {
                        pins.push(ValuePin {
                            name: alias.clone(),
                            binding: Binding::Value,
                            arg_kind: Some(*element),
                            source: PinSource::UnwindSource,
                        });
                    }
                }
            }
        }
        Clause::With { items, .. } => {
            // The projection's scope rule: every item reads the INCOMING
            // pins, never an earlier item of the same WITH — resolve
            // against the snapshot, extend the pins with the outputs.
            let incoming = pins.clone();
            for (index, item) in items.iter().enumerate() {
                pins.extend(item_pins(
                    &item.expr,
                    &SmallName::from_name(&item.output_name(index)),
                    &incoming,
                    params,
                ));
            }
        }
        Clause::Return { items, .. } => {
            // A RETURN's items are the same value-decided bindings a
            // WITH's are — inside a nested body (a CALL subquery's, a
            // WHEN arm's) they are the exported names a later stage or
            // the enclosing statement reads. The top-level terminal
            // RETURN's pins are inert (nothing follows the statement);
            // the walk's push-only, name-scoped rule keeps a body-local
            // collision on the over-veto side (the same reading the
            // WITH arm gives).
            let incoming = pins.clone();
            for (index, item) in items.iter().enumerate() {
                pins.extend(item_pins(
                    &item.expr,
                    &SmallName::from_name(&item.output_name(index)),
                    &incoming,
                    params,
                ));
            }
        }
        Clause::Match { patterns, .. } => {
            // The reuse gate's own classification: every name a pattern
            // binds as a list (a var-length rel, a QPP group variable)
            // is a name whose outer pre-binding the `plain_kind` gate
            // consults.
            for pattern in patterns {
                for (name, binding) in crate::binding::pattern_local_bindings(pattern) {
                    if binding.is_list_like() {
                        varlen_reused.push(name.clone());
                    }
                }
            }
        }
        _ => {}
    });
    Pins {
        pins,
        varlen_reused,
    }
}

/// The one pinned-scope walk's collected state.
struct Pins {
    pins: Vec<ValuePin>,
    varlen_reused: Vec<SmallName>,
}

/// One WITH/LET item's pins: a bare variable passes its incoming pin
/// through whole — both payloads, the provenance with it, so a
/// var-length binding a projection re-sources still reads as the
/// UNWIND/FOR source the var-length reuse gate guards — while a
/// plan-cache placeholder, a caller's parameter or a statically
/// resolved literal pins from its resolved value (the Binding through
/// the one static classifier, a caller parameter never resolving as an
/// auto literal so it stays `Binding::Value`, inert for the property
/// and rejected-kinds rules; the argument kind through the value's
/// typing — the parameter typing for a caller's own: no static kind for
/// a byte array, so it pins nothing, elements dropped for a list, a map
/// the reference's union). An operator expression over either folds
/// through [`pinned_fold_kinds`] — the cold-compile twin's fold over
/// the pin model — pinning one pin per candidate kind: a disagreement
/// adds a candidate (the list's any-decided reads judge each, the
/// over-veto-safe direction), and an empty fold pins nothing.
fn item_pins(
    expr: &Expr,
    output: &SmallName,
    incoming: &[ValuePin],
    params: &BTreeMap<String, Value>,
) -> Vec<ValuePin> {
    if let Expr::Variable(name) = expr {
        return last_pin(incoming, name)
            .map(|pin| ValuePin {
                name: output.clone(),
                ..pin.clone()
            })
            .into_iter()
            .collect();
    }
    if let Some((binding, arg_kind)) = resolved_payloads(expr, params) {
        return vec![ValuePin {
            name: output.clone(),
            binding,
            arg_kind,
            source: PinSource::Projection,
        }];
    }
    pinned_arg_kinds(expr, incoming, params)
        .into_iter()
        .map(|kind| ValuePin {
            name: output.clone(),
            binding: Binding::Value,
            arg_kind: Some(kind),
            source: PinSource::Projection,
        })
        .collect()
}

/// The one dedup — the DoS cap: every fold level's candidates are
/// deduplicated against the fixed kind vocabulary, so a binary node's
/// cross product is bounded by the vocabulary before its own dedup and
/// the fold stays linear in expression size — a deep operator chain
/// over a multi-pinned alias (the push-only, name-scoped pin list can
/// carry several kinds for one name) cannot multiply candidates. The
/// contains check is the mechanism: the vocabulary is small and the
/// candidate vectors stay tiny.
fn deduped<T: PartialEq>(kinds: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out = Vec::new();
    for kind in kinds {
        if !out.contains(&kind) {
            out.push(kind);
        }
    }
    out
}

/// The operator lattice over the pin model — the cold-compile twin's
/// operand resolver (relate-front's `static_type_in`) mirrored over IR
/// expressions, every kind-fold delegated to relate-core's one operator
/// table so the cold compile and the veto's re-derivation can never
/// disagree. Operands resolve through the pins (every decided kind a
/// name carries is a candidate — the flat name-scoped model cannot
/// attribute the expression to one binding, and a mask would
/// under-veto) and the value-decision ladder's placeholder/literal
/// resolution; a caller's parameter declines as an operand exactly as
/// the twin declines it (a parameter reaches this fold as a projected
/// pin, never as itself). The parser's `Comparison` arrives as typed
/// comparison operators — [`DecidedShape::Comparison`], the one shape
/// home — while `IN` and `IS NULL`, distinct parser variants the twin's
/// fold declines, decline here too, and the concatenation is spelled
/// directly: its [`BinaryOp::as_str`] token is not the variant's
/// arithmetic spelling. Every node's result is deduplicated —
/// [`deduped`], the DoS cap — so the fold is linear in expression
/// size. An empty result is an undecided fold.
fn pinned_fold_kinds(expr: &Expr, pins: &[ValuePin]) -> Vec<LiteralValueKind> {
    deduped(match expr {
        // A variable's candidates: every decided kind its pins carry.
        Expr::Variable(name) => pins
            .iter()
            .filter(|pin| pin.name == *name)
            .filter_map(|pin| pin.arg_kind.as_ref().and_then(StaticArgKind::literal_kind))
            .collect::<Vec<_>>(),
        // The ladder's own resolutions: a literal, a folded constant, a
        // placeholder (the installed guard reads it; a caller's own
        // parameter never resolves as one).
        Expr::RuntimeValue(_)
        | Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Parameter(_) => crate::literal::static_arg_value(expr)
            .and_then(|value| LiteralValueKind::of_value(&value))
            .into_iter()
            .collect::<Vec<_>>(),
        // The shape-decided kinds — relate-core's one shape home.
        Expr::List(_) => vec![relate_core::shape_kind(relate_core::DecidedShape::List)],
        Expr::Map(_) => vec![relate_core::shape_kind(relate_core::DecidedShape::Map)],
        Expr::Unary {
            op: unary_op,
            expr: operand,
        } => match unary_op {
            // `NOT` is Boolean by shape — the core table's own
            // unconditional arm, read before the operand fold so an
            // unpinned operand never empties it.
            UnaryOp::Not => relate_core::unary_operator_kind(unary_op.as_str(), None)
                .into_iter()
                .collect::<Vec<_>>(),
            // The sign pair folds the operand's kinds through the one
            // core table, by the token spelling (`UnaryOp::as_str`,
            // the one spelling home).
            UnaryOp::Plus | UnaryOp::Minus => pinned_fold_kinds(operand, pins)
                .iter()
                .filter_map(|kind| relate_core::unary_operator_kind(unary_op.as_str(), Some(*kind)))
                .collect::<Vec<_>>(),
            // The parser's distinct `IsNull` variants, which the twin's
            // own fold declines.
            UnaryOp::IsNull | UnaryOp::IsNotNull => Vec::new(),
        },
        Expr::Binary {
            op: binary_op,
            left,
            right,
        } => match binary_op {
            // The comparison spellings the parser models as its
            // `Comparison` — Boolean by shape, the one shape home.
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Gt
            | BinaryOp::Lte
            | BinaryOp::Gte => vec![relate_core::shape_kind(
                relate_core::DecidedShape::Comparison,
            )],
            // The boolean spellings — the core table's own
            // operand-independent arm, read before the operand fold so
            // an unpinned operand never empties them.
            BinaryOp::And | BinaryOp::Or | BinaryOp::Xor => {
                relate_core::binary_operator_kind(binary_op.as_str(), None, None)
                    .into_iter()
                    .collect::<Vec<_>>()
            }
            // The spellings the twin's fold declines: the parser's
            // distinct `In`, and the concatenation, whose `as_str`
            // token is not the variant's arithmetic spelling.
            BinaryOp::In | BinaryOp::Concat => Vec::new(),
            // Everything else — the arithmetic family, and the string
            // predicates the core table declines — folds through the
            // one core table by the token spelling, over the operands'
            // deduplicated candidate cross product (bounded by the
            // vocabulary before this node's own dedup).
            _ => {
                let op = binary_op.as_str();
                let lefts = pinned_fold_kinds(left, pins);
                let rights = pinned_fold_kinds(right, pins);
                lefts
                    .iter()
                    .flat_map(|left| {
                        rights.iter().filter_map(|right| {
                            relate_core::binary_operator_kind(op, Some(*left), Some(*right))
                        })
                    })
                    .collect::<Vec<_>>()
            }
        },
        // Every other shape — a property read, a call, a CASE, a
        // subscript — is the runtime's, the twin's own catch-all.
        _ => Vec::new(),
    })
}

/// The statically-known kinds one call argument or projection item
/// carries under the pin model — the cold-compile twin's argument
/// resolver (relate-front's `resolve_arg`) mirrored over IR expressions
/// as a candidate set: a variable names every decided kind its pins
/// carry; a placeholder, a caller's parameter or a literal answers its
/// value's kind (the parameter typing for a caller's own — no kind for
/// a byte array, elements dropped for a list); a list decorates with
/// the kinds every item can carry — the candidate-set mirror of
/// `uniform_element`, the twin's one-kind-per-item fold generalized to
/// the flat pin model's candidate sets (an undecided item, or items
/// sharing no kind, defers the decoration: exactly the shapes the
/// twin's uniform fold defers); a map, `count(*)` and a call's declared
/// return answer by shape or name; an operator expression folds through
/// [`pinned_fold_kinds`]. Deduplicated against the fixed vocabulary —
/// the DoS cap. An empty result is an undecided argument.
fn pinned_arg_kinds(
    expr: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
) -> Vec<StaticArgKind> {
    deduped(match expr {
        Expr::Variable(name) => pins
            .iter()
            .filter(|pin| pin.name == *name)
            .filter_map(|pin| pin.arg_kind.clone())
            .collect::<Vec<_>>(),
        Expr::Parameter(name) => match relate_core::auto_literal(name) {
            Some(value) => vec![StaticArgKind::of_literal_value(&value)],
            None => params
                .get(name)
                .and_then(StaticArgKind::of_param_value)
                .into_iter()
                .collect::<Vec<_>>(),
        },
        Expr::RuntimeValue(_)
        | Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_) => crate::literal::static_arg_value(expr)
            .map(|value| StaticArgKind::of_literal_value(&value))
            .into_iter()
            .collect::<Vec<_>>(),
        Expr::List(items) => {
            // The element decoration: the kinds every item can carry —
            // the running intersection of the items' candidate sets.
            let mut shared: Option<Vec<StaticArgKind>> = None;
            for item in items {
                let kinds = pinned_arg_kinds(item, pins, params);
                // An undecided item defers the decoration — the twin's
                // `uniform_element` sees a `None` item and answers
                // none.
                if kinds.is_empty() {
                    return vec![StaticArgKind::List(None)];
                }
                match &mut shared {
                    None => shared = Some(kinds),
                    Some(running) => running.retain(|kind| kinds.contains(kind)),
                }
            }
            match shared {
                // Items sharing no kind — or an empty list — stay
                // undecorated, the shapes the twin's uniform fold
                // defers; each surviving kind decorates one candidate.
                Some(kinds) if !kinds.is_empty() => kinds
                    .into_iter()
                    .map(|kind| StaticArgKind::List(Some(Box::new(kind))))
                    .collect::<Vec<_>>(),
                _ => vec![StaticArgKind::List(None)],
            }
        }
        Expr::Map(_) => vec![StaticArgKind::from(relate_core::shape_kind(
            relate_core::DecidedShape::Map,
        ))],
        Expr::CountStar => vec![StaticArgKind::Integer],
        Expr::Function { name, .. } => name
            .with_str(|name| relate_core::static_call_return(&name.to_ascii_lowercase()))
            .into_iter()
            .collect::<Vec<_>>(),
        // The operator family folds through the operand twin — and
        // every shape the twin's argument resolver defers (a property
        // read, a CASE, a subscript) defers here too, its own
        // catch-all.
        _ => pinned_fold_kinds(expr, pins)
            .into_iter()
            .map(StaticArgKind::from)
            .collect::<Vec<_>>(),
    })
}

/// The value-decision ladder stated once — the two payload derivations an
/// expression resolved under the installed auto-literal guard and the
/// caller's parameter values carries: a plan-cache placeholder (its
/// replaced literal's value: the [`Binding`] through the one static
/// classifier, the [`StaticArgKind`] through the value's kind), a
/// caller's parameter (the parameter typing for the argument kind — no
/// static kind for a byte array, so the parameter pins nothing, the
/// shape `static_args::resolve_arg` already spells — and
/// `Binding::Value`, which keeps it inert for the property and
/// rejected-kinds rules: a caller parameter never resolves as an auto
/// literal, so the parameterized statements keep their hits), or a
/// statically-resolved literal. A bare variable is not this ladder's —
/// its payloads are the pinned aliases' ([`last_pin`]) — and an
/// operator expression, a parameter-itemed list or a call's declared
/// return over either is [`pinned_arg_kinds`]'.
/// `None`: not value-decided.
fn resolved_payloads(
    expr: &Expr,
    params: &BTreeMap<String, Value>,
) -> Option<(Binding, Option<StaticArgKind>)> {
    if let Expr::Parameter(name) = expr {
        return match relate_core::auto_literal(name) {
            Some(value) => Some((
                Binding::of_static_expr(expr).unwrap_or(Binding::Value),
                Some(StaticArgKind::of_literal_value(&value)),
            )),
            None => params.get(name).and_then(|value| {
                StaticArgKind::of_param_value(value).map(|kind| (Binding::Value, Some(kind)))
            }),
        };
    }
    let value = crate::literal::static_arg_value(expr)?;
    Some((
        Binding::of_static_expr(expr).unwrap_or(Binding::Value),
        Some(StaticArgKind::of_literal_value(&value)),
    ))
}

/// The LAST pin for `name` — the scope rule a later projection rebinding
/// follows (F-1-4's one lookup: both payload readers consult it).
fn last_pin<'a>(pins: &'a [ValuePin], name: &SmallName) -> Option<&'a ValuePin> {
    pins.iter().rev().find(|pin| pin.name == *name)
}

/// Whether ANY pin for `name` carries a decided element binding — the
/// name-scoped read the map-read arm uses.
fn any_element_pin(pins: &[ValuePin], name: &SmallName) -> bool {
    pins.iter()
        .any(|pin| pin.name == *name && pin.binding != Binding::Value)
}

/// Whether `plan` holds an UNWIND/FOR whose verdict turns on the source
/// values in a way the template text does not capture: a pinned alias —
/// WITH/LET pass-throughs included — reaches a position whose answer
/// flips with the classification:
/// - a map-read ([`crate::expr_check::map_read_operand`]) or a builtin
///   whose rejected-kinds row refuses the kind
///   ([`crate::expr_check::call_rejects_first_arg`]): reject when the
///   elements pin a non-map kind, admit otherwise (`UNWIND [] AS t
///   RETURN t.x` and `UNWIND [1] AS t RETURN t.x` share one template);
/// - a var-length relationship reuse (the `plain_kind` gate in
///   `crate::pattern`): admits only a list kind, so a map-valued source
///   rejects where a list-valued one planned.
///
/// Reads the one pinned-scope walk's [`Binding`] payload
/// ([`collect_value_pins`]); the typed-builtin-argument rule reads the
/// same walk's `StaticArgKind` payload
/// ([`plan_has_bound_typed_argument`]).
fn plan_has_bound_unwind_element_access(plan: &LogicalPlan, pins: &Pins) -> bool {
    let pinned = &pins.pins;
    if pinned.is_empty() {
        return false;
    }
    // A var-length reuse of a list-sourced alias flips with the verdict:
    // veto unless the current values classify as a list. Only an
    // UNWIND-sourced pin trips it — the gate's input is an UNWIND/FOR
    // source, which a pass-through item hands on (a projected alias
    // reads the same), while a projected parameter keeping its hits is
    // the documented property.
    if pinned.iter().any(|pin| {
        pin.source == PinSource::UnwindSource
            && !pin.binding.is_list_like()
            && pins.varlen_reused.contains(&pin.name)
    }) {
        return true;
    }
    plan_any_expr(plan, &mut |expr| {
        if let Some(base) = crate::expr_check::map_read_operand(expr) {
            return matches!(base, Expr::Variable(v) if any_element_pin(pinned, v));
        }
        if let Expr::Function { name, args, .. } = expr {
            if let Some(Expr::Variable(v)) = args.first() {
                return pinned
                    .iter()
                    .filter(|pin| pin.name == *v)
                    .any(|pin| crate::expr_check::call_rejects_first_arg(name, args, pin.binding));
            }
        }
        false
    })
}

/// Whether `plan` holds a typed-builtin call site whose verdict turns on
/// the parameter values in a way the template text does not capture
/// (REL8-2835): a call argument relate-core's static input table judges
/// — the argument itself a parameter, or a variable whose kind the
/// values decide (an UNWIND/FOR alias's uniform elements, a WITH/LET
/// item projected from a parameter, a placeholder or a pinned alias).
/// Reads the one pinned-scope walk's `StaticArgKind` payload
/// ([`collect_value_pins`]); a caller parameter never resolves as an
/// auto literal, so it reads the effective map directly.
fn plan_has_bound_typed_argument(
    plan: &LogicalPlan,
    pins: &Pins,
    params: &BTreeMap<String, Value>,
) -> bool {
    if pins.pins.is_empty() && params.is_empty() {
        return false;
    }
    plan_any_expr(plan, &mut |expr| {
        let Expr::Function { name, args, .. } = expr else {
            return false;
        };
        let Some(signature) =
            name.with_str(|name| relate_core::static_input_signature(&name.to_ascii_lowercase()))
        else {
            return false;
        };
        if !signature.judges_count(args.len()) {
            return false;
        }
        let rejected = args
            .iter()
            .enumerate()
            .any(|(position, arg)| bound_arg_rejects(arg, &pins.pins, params, signature, position));
        rejected
    })
}

/// Whether the values decide a kind the table refuses for one call
/// argument: [`pinned_arg_kinds`] collects the candidates once — the
/// pins' kinds for a variable, the value-decision ladder's kind for a
/// placeholder, a caller's parameter or a literal, the decorated
/// element kinds for a parameter-itemed list, and the operator fold's
/// kinds for an operator expression over any of them — and one
/// rejection test runs over them (the one spelling). Every read is the
/// over-veto-safe direction: a collision costs one uncached compile, a
/// mask would serve a plan the cold compile rejects.
fn bound_arg_rejects(
    arg: &Expr,
    pins: &[ValuePin],
    params: &BTreeMap<String, Value>,
    signature: &relate_core::StaticInputSignature,
    position: usize,
) -> bool {
    pinned_arg_kinds(arg, pins, params)
        .into_iter()
        .any(|kind| relate_core::static_input_rejection(signature, position, &kind).is_some())
}
