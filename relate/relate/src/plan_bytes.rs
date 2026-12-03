//! Retained logical size of a compiled statement and a plan-cache entry.
//!
//! The walk charges every clause and expression the IR walker visits, plus
//! the string payloads those nodes own. `Value::logical_bytes` covers
//! extracted literals. Sizes round up to the workspace quantum at the
//! reservation, not here.

use std::cell::Cell;

use relate_core::{str_logical_bytes, Value};
use relate_ir::{
    walk_clauses, walk_pattern_payloads, walk_query, Clause, Expr, MapProjectionItem, PathPattern,
    PatternPayload, Query,
};
use relate_names::{SmallName, Token, TokenId};
use relate_planner::LogicalPlan;

use crate::plan_footprint::{PlanFootprint, SeekRecord};

/// Heap overhead charged for one visited clause or expression node.
const NODE_BYTES: u64 = 64;

/// Logical bytes of one cache entry: template, lowered query, plan, raw
/// text, extracted values, and the plan's token footprint.
pub(crate) fn entry_bytes(
    template: &str,
    query: &Query,
    plan: &LogicalPlan,
    text: &str,
    values: &[(String, Value)],
    spellings: &[relate_parser::AuthoredSpelling],
    footprint: &PlanFootprint,
) -> u64 {
    str_logical_bytes(template)
        .saturating_add(query_bytes(query))
        .saturating_add(plan_bytes(plan))
        .saturating_add(str_logical_bytes(text))
        .saturating_add(values_bytes(values))
        .saturating_add(spellings_bytes(spellings))
        .saturating_add(footprint_bytes(footprint))
}

/// Logical bytes of the raw record's authored spellings (ADR-0718): each
/// pair's two strings — the same charge `values_bytes` makes of the
/// values they parallel, so the stored naming input is never free.
fn spellings_bytes(spellings: &[relate_parser::AuthoredSpelling]) -> u64 {
    pairs_bytes(spellings, |spelling| {
        (
            str_logical_bytes(&spelling.placeholder),
            str_logical_bytes(&spelling.authored),
        )
    })
}

/// The one pairs fold `values_bytes` and `spellings_bytes` share: each
/// entry's name charge and its payload charge, saturated — the name
/// charge has one home, never two folds.
fn pairs_bytes<T>(items: &[T], charge: impl Fn(&T) -> (u64, u64)) -> u64 {
    items.iter().fold(0u64, |total, item| {
        let (name, payload) = charge(item);
        total.saturating_add(name).saturating_add(payload)
    })
}

/// Logical bytes of a plan's token footprint (ADR-0687): the property-key
/// ids and the counted label and relationship-type entries beside them,
/// plus each recorded seek's own record and bound expression.
fn footprint_bytes(footprint: &PlanFootprint) -> u64 {
    let counted = (footprint.labels.len() as u64)
        .saturating_add(footprint.rel_types.len() as u64)
        .saturating_mul(std::mem::size_of::<(TokenId, Option<u64>)>() as u64);
    (footprint.prop_keys.len() as u64)
        .saturating_mul(std::mem::size_of::<TokenId>() as u64)
        .saturating_add(counted)
        .saturating_add(
            footprint
                .seeks
                .iter()
                .fold(0u64, |total, seek| total.saturating_add(seek_bytes(seek))),
        )
}

/// One seek record's logical bytes: the record itself, its bound
/// expression's node, and that expression's own payload.
fn seek_bytes(seek: &SeekRecord) -> u64 {
    (std::mem::size_of::<SeekRecord>() as u64)
        .saturating_add(NODE_BYTES)
        .saturating_add(expr_payload(&seek.bound))
}

/// Logical bytes of the plan an original compile keeps while it runs.
pub(crate) fn plan_bytes(plan: &LogicalPlan) -> u64 {
    let mut bytes = NODE_BYTES;
    let mut stage = Some(plan);
    while let Some(current) = stage {
        for part in &current.parts {
            add_clauses(part, &mut bytes);
        }
        stage = current.next.as_deref();
    }
    bytes
}

fn query_bytes(query: &Query) -> u64 {
    let bytes = Cell::new(NODE_BYTES);
    walk_query(
        query,
        &mut |clause| add(&bytes, NODE_BYTES.saturating_add(clause_payload(clause))),
        &mut |expr| add(&bytes, NODE_BYTES.saturating_add(expr_payload(expr))),
    );
    bytes.get()
}

fn add_clauses(clauses: &[Clause], total: &mut u64) {
    let bytes = Cell::new(0u64);
    walk_clauses(
        clauses,
        &mut |clause| add(&bytes, NODE_BYTES.saturating_add(clause_payload(clause))),
        &mut |expr| add(&bytes, NODE_BYTES.saturating_add(expr_payload(expr))),
    );
    *total = total.saturating_add(bytes.get());
}

fn add(bytes: &Cell<u64>, more: u64) {
    bytes.set(bytes.get().saturating_add(more));
}

fn values_bytes(values: &[(String, Value)]) -> u64 {
    pairs_bytes(values, |(name, value)| {
        (str_logical_bytes(name), value.logical_bytes())
    })
}

fn name_bytes(name: &SmallName) -> u64 {
    name.with_str(str_logical_bytes)
}

fn clause_payload(clause: &Clause) -> u64 {
    match clause {
        Clause::Call { name, .. } => name_bytes(name),
        Clause::Unwind { alias, .. }
        | Clause::Foreach {
            variable: alias, ..
        } => name_bytes(alias),
        Clause::With { items, .. } | Clause::Return { items, .. } => {
            items.iter().fold(0u64, |total, item| {
                total
                    .saturating_add(item.alias.as_ref().map(name_bytes).unwrap_or(0))
                    .saturating_add(
                        item.source_text
                            .as_deref()
                            .map(str_logical_bytes)
                            .unwrap_or(0),
                    )
            })
        }
        Clause::CreateIndex {
            name,
            label,
            property,
            ..
        } => name
            .as_deref()
            .map(str_logical_bytes)
            .unwrap_or(0)
            .saturating_add(name_bytes(label))
            .saturating_add(name_bytes(property)),
        Clause::DropIndex { target, .. } => match target {
            relate_ir::DropIndexTarget::Name(name) => str_logical_bytes(name),
            relate_ir::DropIndexTarget::Schema { label, property } => {
                name_bytes(label).saturating_add(name_bytes(property))
            }
        },
        Clause::LoadCsv {
            variable,
            field_terminator,
            ..
        } => name_bytes(variable).saturating_add(
            field_terminator
                .as_deref()
                .map(str_logical_bytes)
                .unwrap_or(0),
        ),
        Clause::Match { patterns, .. } => tokens_bytes(patterns),
        Clause::Catalog(_)
        | Clause::Create { .. }
        | Clause::Merge { .. }
        | Clause::Delete { .. }
        | Clause::Set { .. }
        | Clause::Remove { .. }
        | Clause::ShowIndexes
        | Clause::Finish
        | Clause::CallSubquery { .. }
        | Clause::Conditional { .. }
        | Clause::Use { .. } => 0,
    }
}

/// Bytes of the tokens a pattern list carries beside its names (ADR-0541),
/// counted once per pattern from the authoritative view: the same
/// compact-versus-elements selection the IR's payload walk applies to names.
fn tokens_bytes(patterns: &[PathPattern]) -> u64 {
    let mut entries = 0u64;
    for path in patterns {
        walk_pattern_payloads(path, &mut |payload| match payload {
            PatternPayload::Node(node) => {
                entries += (node.labels.len() + node.prop_keys.len()) as u64
            }
            PatternPayload::Relationship(rel) => {
                entries += (rel.types.len() + rel.prop_keys.len()) as u64
            }
            PatternPayload::Quantified(_) => {}
        });
    }
    entries.saturating_mul(std::mem::size_of::<Token>() as u64)
}

fn expr_payload(expr: &Expr) -> u64 {
    match expr {
        Expr::String(text) | Expr::Parameter(text) => str_logical_bytes(text),
        Expr::RuntimeValue(value) => value.logical_bytes(),
        Expr::Property { key, .. } => {
            name_bytes(key).saturating_add(std::mem::size_of::<Token>() as u64)
        }
        Expr::Variable(name)
        | Expr::Function { name, .. }
        | Expr::ListComp { ident: name, .. }
        | Expr::Quantifier { ident: name, .. } => name_bytes(name),
        Expr::MapComp {
            key_ident,
            value_ident,
            ..
        } => key_ident
            .as_ref()
            .map(name_bytes)
            .unwrap_or(0)
            .saturating_add(name_bytes(value_ident)),
        Expr::Reduce {
            accumulator, ident, ..
        }
        | Expr::AllReduce {
            accumulator, ident, ..
        } => name_bytes(accumulator).saturating_add(name_bytes(ident)),
        Expr::IsNormalized { form, .. } => form.as_deref().map(str_logical_bytes).unwrap_or(0),
        Expr::Map(entries) => entries.iter().fold(0u64, |total, (key, _)| {
            total.saturating_add(str_logical_bytes(key))
        }),
        Expr::MapProjection { items, .. } => items.iter().fold(0u64, |total, item| {
            let name = match item {
                MapProjectionItem::KeyValue { key, .. }
                | MapProjectionItem::Property { key }
                | MapProjectionItem::Variable { name: key } => Some(key),
                MapProjectionItem::AllProperties => None,
            };
            total.saturating_add(name.map(name_bytes).unwrap_or(0))
        }),
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Star
        | Expr::DynamicProperty { .. }
        | Expr::LabelPredicate { .. }
        | Expr::List(_)
        | Expr::PathConstruct { .. }
        | Expr::Unary { .. }
        | Expr::Binary { .. }
        | Expr::CountStar
        | Expr::Case { .. }
        | Expr::Subscript { .. }
        | Expr::Slice { .. }
        | Expr::IsType { .. }
        | Expr::ChronoCompare { .. }
        | Expr::DistanceMetric(_)
        | Expr::PatternPred { .. }
        | Expr::ShortestPath { .. }
        | Expr::ExistsSubquery { .. }
        | Expr::CountSubquery { .. }
        | Expr::CollectSubquery { .. } => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns_of(cypher: &str) -> Vec<PathPattern> {
        let query = relate_front::parse_and_lower(cypher).unwrap();
        let Clause::Match { patterns, .. } = &query.parts[0].clauses[0] else {
            panic!("expected MATCH first");
        };
        patterns.clone()
    }

    /// Each pattern is charged once, from its authoritative view: the
    /// compact `nodes`/`rels` for a plain pattern, the `elements` for a
    /// quantified (GPM) one.
    #[test]
    fn tokens_are_counted_once_per_pattern_in_either_view() {
        let entry = std::mem::size_of::<Token>() as u64;
        let compact = patterns_of("MATCH (n:Person)-[:KNOWS]->(m:Person) RETURN m");
        assert!(!compact[0].needs_gpm());
        assert_eq!(tokens_bytes(&compact), 3 * entry);

        let gpm = patterns_of("MATCH (n:Person) ((a)-[:KNOWS]->(b:Person)){1,2} (m) RETURN m");
        assert!(gpm[0].needs_gpm());
        assert_eq!(tokens_bytes(&gpm), 3 * entry);
    }

    /// Property-key tokens of node and relationship patterns are charged
    /// beside the label and type tokens.
    #[test]
    fn pattern_prop_key_tokens_are_counted() {
        let entry = std::mem::size_of::<Token>() as u64;
        // Lowering mints no key tokens (planning resolves them), so the
        // entries are stamped here as resolution would leave them.
        let mut patterns =
            patterns_of("MATCH (n:Person {name: 'a', age: 1})-[:KNOWS {w: 1}]->(m) RETURN m");
        let keyed = |name: &str| (SmallName::from_name(name), Token::Unresolved);
        patterns[0].nodes[0].prop_keys = vec![keyed("name"), keyed("age")];
        patterns[0].rels[0].prop_keys = vec![keyed("w")];
        assert_eq!(tokens_bytes(&patterns), (1 + 2 + 1 + 1) * entry);
    }

    /// ADR-0687: an entry is charged for its plan's footprint — every
    /// counted label and relationship-type entry, every property-key id
    /// and every recorded seek cardinality — so the cache hold covers it.
    #[test]
    fn entry_bytes_charges_the_footprint() {
        let query = relate_front::parse_and_lower("RETURN 1 AS one").unwrap();
        let plan = relate_planner::plan(query.clone(), &mut |_| false).unwrap();
        let bare = entry_bytes(
            "t",
            &query,
            &plan,
            "RETURN 1 AS one",
            &[],
            &[],
            &PlanFootprint::default(),
        );
        let seek = |planned: u64, bound: i64| SeekRecord {
            label: SmallName::from_name("Person"),
            prop: SmallName::from_name("age"),
            op: relate_ir::BinaryOp::Eq,
            bound: Expr::Int(bound),
            planned,
        };
        let footprint = PlanFootprint {
            labels: vec![(TokenId(0), Some(3))],
            rel_types: vec![(TokenId(1), Some(8))],
            prop_keys: vec![TokenId(2)],
            seeks: vec![seek(3, 1), seek(5, 2)],
            buckets: Vec::new(),
            absent: false,
        };
        let charged = entry_bytes("t", &query, &plan, "RETURN 1 AS one", &[], &[], &footprint);
        assert_eq!(
            charged - bare,
            2 * std::mem::size_of::<(TokenId, Option<u64>)>() as u64
                + std::mem::size_of::<TokenId>() as u64
                + 2 * (std::mem::size_of::<SeekRecord>() as u64 + NODE_BYTES)
        );
    }

    /// A property access carries one token beside its key name.
    #[test]
    fn property_expression_counts_its_key_token() {
        let entry = std::mem::size_of::<Token>() as u64;
        let expr = Expr::property(Expr::Variable("n".into()), "name".into());
        assert_eq!(
            expr_payload(&expr),
            name_bytes(&SmallName::from_name("name")) + entry
        );
    }
}
