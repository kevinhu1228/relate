//! The columnar aggregate fold (ADR-0734 point 3, "Aggregate"): when a
//! column source serves the scan-shaped single node, the aggregate folds a
//! decoded typed column row group by row group into the same accumulators the
//! morsel sink uses, instead of one `Value` per row.
//!
//! Per row group the fold either
//! - skips it when the predicate's zone evaluation proves no row matches,
//! - folds it from its zone without decoding a column, when the predicate is
//!   answered by the zone of the same column and no label or other per-row
//!   filter remains (count always reads the zone; min and max only over an
//!   exact numeric bound — a string zone's bounds are truncation bounds and
//!   decline; a sum declines), or
//! - decodes the group's columns, admits its rows under the node's label and
//!   predicate program, and folds the survivors — a label-subset group is
//!   decoded and streamed this way.
//!
//! Grouping keys use dictionary codes: one decoded key column is re-encoded
//! as distinct values plus one code per row, and a group is a code tuple, so
//! a grouped count folds codes instead of re-keying a value per row. A key
//! residual in one part (not uniformly promoted across the covered parts)
//! declines the decoded path, so the ordinary aggregate answers what the
//! compact records hold. No `Vec` of all rows exists: one row group's decoded
//! columns live at a time, and the charged state is the group table.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use indexmap::map::Entry;
use indexmap::IndexMap;

use relate_core::{Error, NodeId, Result, Value};
use relate_ir::{single_var_of, BinaryOp, Expr, NodePattern};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::eval::bytecode::{SelectionMask, BATCH_ROWS};
use crate::eval::{eval, is_agg_expr};
use crate::exec::agg_fold::{
    finish_folded_rows, fold_return, project_ranked_row, FoldOutput, FoldedReturn, Rank,
};
use crate::exec::chunk::{Column, ColumnZone};
use crate::exec::kernels::matcher::Chain;
use crate::exec::kernels::program::{compile_node, Prog};
use crate::exec::match_folds::FoldCtx;
use crate::exec::morsel_agg_types::{classify_agg, classify_key, AggAccum, AggSpec, KeySpec};
use crate::exec::morsel_pipeline::PreparedNodeFilter;
use crate::exec::pushdown::flatten_and_owned;
use crate::group_key::GroupKey;
use crate::overlay::{ExecGraph, RetainedTotal, SeatShape};
use crate::pattern_walk::{bind_node_stub, node_candidates};
use crate::row::Row;

// The test-side high-water mark of the fold's charged group state: the
// streaming differential reads it to show the retained total is the group
// table, independent of how many row groups the source decodes.
#[cfg(test)]
thread_local! {
    static PEAK_RETAINED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Take (and clear) the fold's peak charged group bytes.
#[cfg(test)]
pub(crate) fn take_peak_retained() -> u64 {
    PEAK_RETAINED.with(|peak| peak.replace(0))
}

#[cfg(test)]
fn note_peak_retained(bytes: u64) {
    PEAK_RETAINED.with(|peak| peak.set(peak.get().max(bytes)));
}

/// The fold's charged state: one accumulator set (ungrouped) or one per
/// distinct group.
enum Store {
    Ungrouped(Vec<AggAccum>),
    Grouped(IndexMap<Vec<GroupKey>, (Vec<Value>, Vec<AggAccum>)>),
}

/// A predicate the same column's zone answers for a whole group.
struct ZoneFold {
    op: BinaryOp,
    bound: Value,
    /// The predicate key's zone position in the bucket's zone vector.
    zone_index: usize,
}

/// One decoded key column re-encoded as a dictionary: the distinct values in
/// first-seen order and one code per row.
struct KeyDictionary {
    values: Vec<Value>,
    codes: Vec<u32>,
}

impl KeyDictionary {
    fn of(column: &Column) -> Self {
        let mut index: IndexMap<GroupKey, u32> = IndexMap::new();
        let mut values = Vec::new();
        let mut codes = Vec::with_capacity(column.len());
        for row in 0..column.len() {
            let value = column.value_at(row);
            let key = GroupKey::new(&value);
            let code = match index.get(&key) {
                Some(&code) => code,
                None => {
                    let code = values.len() as u32;
                    index.insert(key, code);
                    values.push(value);
                    code
                }
            };
            codes.push(code);
        }
        Self { values, codes }
    }
}

/// One grouping key's per-bucket encoding: a decoded property column's
/// dictionary, or the bucket's node ids as the dictionary.
enum KeyCodes {
    Prop(KeyDictionary),
    Node { ids: Vec<NodeId>, codes: Vec<u32> },
}

impl KeyCodes {
    fn code(&self, row: usize) -> u32 {
        match self {
            KeyCodes::Prop(dict) => dict.codes[row],
            KeyCodes::Node { codes, .. } => codes[row],
        }
    }

    fn value(&self, code: u32, graph: &ExecGraph<'_>) -> Value {
        match self {
            KeyCodes::Prop(dict) => dict.values[code as usize].clone(),
            KeyCodes::Node { ids, .. } => bind_node_stub(graph, ids[code as usize]),
        }
    }
}

/// Try the columnar aggregate fold for the `MATCH` at `clauses[0]`.
pub(crate) fn try_fold(ctx: &FoldCtx<'_>) -> Result<Option<FoldedReturn>> {
    let graph = ctx.graph;
    let params = ctx.params;

    // Only a whole-population scan: the top-level single empty seed row (or
    // the routing probe's no rows). A correlated MATCH declines to the
    // ordinary aggregate.
    let seed_only = ctx.rows.is_empty() || (ctx.rows.len() == 1 && ctx.rows[0].is_empty());
    if !seed_only {
        return Ok(None);
    }
    let [path] = ctx.patterns else {
        return Ok(None);
    };
    if !path.rels.is_empty()
        || path.nodes.len() != 1
        || path.has_path_name()
        || path.needs_gpm()
        || path.is_shortest_path_function
    {
        return Ok(None);
    }
    if graph.has_write_overlay() || graph.base().column_source_parts() == 0 {
        return Ok(None);
    }
    let Some(output) = fold_return(ctx.tail, params) else {
        return Ok(None);
    };
    let node = &path.nodes[0];
    let Some(var) = node.variable.as_ref() else {
        return Ok(None);
    };

    let conjuncts = ctx.where_clause.map(flatten_and_owned).unwrap_or_default();
    // A multi-conjunct predicate stays with the batch filter's compiled
    // program: the fold's edge is the single-predicate zone/column shape.
    if conjuncts.len() > 1 {
        return Ok(None);
    }
    for conjunct in &conjuncts {
        match single_var_of(conjunct) {
            Some(v) if v == *var => {}
            _ => {
                return Ok(None);
            }
        }
    }

    // The 0-hop chain the one classification resolves against, and the node's
    // admission target (labels, property map, predicate program).
    let mut grouped: BTreeMap<SmallName, Vec<&Expr>> = BTreeMap::new();
    grouped.insert(var.clone(), conjuncts.iter().collect());
    let Some(start) = compile_node(node, &grouped) else {
        return Ok(None);
    };
    let chain = Chain {
        start,
        hops: Vec::new(),
    };

    let mut key_specs: Vec<KeySpec> = Vec::new();
    let mut agg_specs: Vec<AggSpec> = Vec::new();
    let mut ranks = Vec::with_capacity(output.items.len());
    for item in output.items {
        if is_agg_expr(&item.expr) {
            let Some(spec) = classify_agg(&chain, &item.expr) else {
                return Ok(None);
            };
            if !aggregate_supported(&spec) {
                return Ok(None);
            }
            ranks.push(Rank::Agg(agg_specs.len()));
            agg_specs.push(spec);
        } else {
            let Some(spec) = classify_key(&chain, &item.expr) else {
                return Ok(None);
            };
            ranks.push(Rank::Key(key_specs.len()));
            key_specs.push(spec);
        }
    }

    // The property keys a column must answer: the grouping keys and the
    // aggregates' arguments, in first-mention order.
    let mut keys: Vec<NamedToken> = Vec::new();
    for spec in &key_specs {
        if let KeySpec::NodeProp(_, token) = spec {
            push_key(&mut keys, token);
        }
    }
    for spec in &agg_specs {
        if let Some(token) = agg_prop(spec) {
            push_key(&mut keys, token);
        }
    }
    let names: Vec<String> = keys.iter().map(|(name, _)| name.to_string()).collect();
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    if !graph.base().columnar_uniform_keys(&name_refs) {
        return Ok(None);
    }

    // The zone fold's plan, if one applies; its predicate key joins the zone
    // request (but is never decoded by a zone fold).
    let zone_plan = zone_fold_plan(&chain.start.prog, node, &conjuncts, &key_specs, &agg_specs);
    let mut zone_keys = keys;
    let zone_fold = match zone_plan {
        Some((op, bound_expr, pred_key)) => {
            let bound = eval(graph, &Row::new(), &bound_expr, params)?;
            let zone_index = if let Some(index) = zone_index(&zone_keys, &pred_key) {
                index
            } else {
                zone_keys.push(pred_key);
                zone_keys.len() - 1
            };
            Some(ZoneFold {
                op,
                bound,
                zone_index,
            })
        }
        None => None,
    };

    let candidates = node_candidates(graph, node, &Row::new(), params, &conjuncts)?;
    // A candidate a commit changed since the source attached (ADR-0734 point
    // 6) is no longer answerable from the base columns: the whole fold
    // declines and the ordinary aggregate answers from the compact records.
    if !graph
        .base()
        .columnar_serves_batch(graph.snapshot_ts(), &candidates)
    {
        return Ok(None);
    }
    let mut retained = graph.retain_bytes(0)?;
    let mut store = if key_specs.is_empty() {
        Store::Ungrouped(agg_specs.iter().map(AggAccum::new).collect())
    } else {
        Store::Grouped(IndexMap::new())
    };

    if !candidates.is_empty() {
        let Some(buckets) = graph.node_zone_groups(&candidates, &zone_keys)? else {
            return Ok(None);
        };
        let exec_ctx = ExecCtx::new(graph, params);
        let mut filter = PreparedNodeFilter::prepare(exec_ctx, &chain.start)?;

        for bucket in &buckets {
            let ids: Vec<NodeId> = bucket
                .indices
                .iter()
                .map(|&index| candidates[index])
                .collect();
            if ids.is_empty() {
                continue;
            }
            // A zone-entailed group folds from its statistics without
            // decoding a column. Only an ungrouped fold can do this: a
            // grouping key needs the per-row values.
            if let Some(zf) = &zone_fold {
                if bucket.rows == ids.len() {
                    if let Some(zone) = bucket.zones.get(zf.zone_index).and_then(Option::as_ref) {
                        if zone_bounds_are_values(&agg_specs, zone)
                            && zone_entails(zf.op, &zf.bound, zone)
                        {
                            if let Store::Ungrouped(accs) = &mut store {
                                fold_zone(accs, &agg_specs, ids.len(), zone, graph, &mut retained)?;
                                continue;
                            }
                        }
                    }
                }
            }

            let survivors = admit_bucket(exec_ctx, &mut filter, &ids)?;
            if survivors.is_empty() {
                continue;
            }
            let survivor_ids: Vec<NodeId> = survivors;
            let key_codes = key_codes(graph, &key_specs, &survivor_ids)?;
            // One decoded column per distinct aggregate key; the aggregate
            // slots index it, so a key two aggregates share is decoded once.
            let mut decoded: Vec<Option<Column>> = Vec::new();
            let mut decoded_slot: HashMap<String, usize> = HashMap::new();
            let mut agg_slots: Vec<Option<usize>> = Vec::with_capacity(agg_specs.len());
            for spec in &agg_specs {
                let Some(token) = agg_prop(spec) else {
                    agg_slots.push(None);
                    continue;
                };
                let name = token.0.to_string();
                let slot = match decoded_slot.get(&name) {
                    Some(&slot) => slot,
                    None => {
                        let Some(column) = graph.base().columnar_scan_column(
                            &name,
                            &survivor_ids,
                            graph.snapshot_ts(),
                        )?
                        else {
                            return Ok(None);
                        };
                        let slot = decoded.len();
                        decoded.push(Some(column));
                        decoded_slot.insert(name, slot);
                        slot
                    }
                };
                agg_slots.push(Some(slot));
            }

            let mut local: HashMap<Vec<u32>, usize> = HashMap::new();
            for (row, &id) in survivor_ids.iter().enumerate() {
                let codes: Vec<u32> = key_codes.iter().map(|codes| codes.code(row)).collect();
                fold_row(
                    graph,
                    &agg_specs,
                    &key_codes,
                    &decoded,
                    &agg_slots,
                    &codes,
                    id,
                    row,
                    &mut store,
                    &mut local,
                    &mut retained,
                )?;
            }
        }
    }

    let rows = finish(&output, &ranks, store)?;
    Ok(Some(finish_folded_rows(graph, &output, rows)?))
}

fn push_key(keys: &mut Vec<NamedToken>, token: &NamedToken) {
    if !keys.iter().any(|(name, _)| *name == token.0) {
        keys.push(token.clone());
    }
}

fn zone_index(zone_keys: &[NamedToken], key: &NamedToken) -> Option<usize> {
    zone_keys.iter().position(|(name, _)| *name == key.0)
}

/// Whether the fold carries this aggregate: count, min, max and sum over a
/// node slot, never a distinct variant or an argument the decoded column
/// cannot answer (a collect or an arbitrary expression).
fn aggregate_supported(spec: &AggSpec) -> bool {
    matches!(
        spec,
        AggSpec::CountStar
            | AggSpec::CountNode {
                distinct: false,
                ..
            }
            | AggSpec::CountNodeProp {
                distinct: false,
                ..
            }
            | AggSpec::SumNodeProp {
                distinct: false,
                ..
            }
            | AggSpec::MinNodeProp { .. }
            | AggSpec::MaxNodeProp { .. }
    )
}

/// The property an aggregate reads, if any.
fn agg_prop(spec: &AggSpec) -> Option<&NamedToken> {
    match spec {
        AggSpec::CountNodeProp { prop, .. }
        | AggSpec::SumNodeProp { prop, .. }
        | AggSpec::MinNodeProp { prop, .. }
        | AggSpec::MaxNodeProp { prop, .. } => Some(prop),
        _ => None,
    }
}

/// The zone fold's plan: a single comparison on one property, answered from
/// that property's zone for a whole group, with no label, property map or
/// other per-row filter, and only zone-computable aggregates (count, min and
/// max over the same key; a sum needs the values and declines).
fn zone_fold_plan(
    prog: &Prog,
    node: &NodePattern,
    conjuncts: &[Expr],
    key_specs: &[KeySpec],
    agg_specs: &[AggSpec],
) -> Option<(BinaryOp, Expr, NamedToken)> {
    if !key_specs.is_empty() || conjuncts.len() != 1 {
        return None;
    }
    if !node.labels.is_empty()
        || node.label_expr.is_some()
        || node.properties.is_some()
        || node.where_clause.is_some()
    {
        return None;
    }
    let Prog::Cmp { key, op, bound } = prog else {
        return None;
    };
    if !matches!(
        op,
        BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Gt | BinaryOp::Lte | BinaryOp::Gte
    ) {
        return None;
    }
    for spec in agg_specs {
        let zone_computable = match spec {
            AggSpec::CountStar | AggSpec::CountNode { .. } => true,
            AggSpec::CountNodeProp { prop, .. }
            | AggSpec::MinNodeProp { prop, .. }
            | AggSpec::MaxNodeProp { prop, .. } => prop.0 == key.0,
            _ => false,
        };
        if !zone_computable {
            return None;
        }
    }
    Some((*op, bound.clone(), key.clone()))
}

/// Whether `zone` proves every (non-null) value of the group satisfies
/// `op bound`. A group holding a null cannot be proved: a comparison drops
/// nulls, so a count over the group would overcount.
fn zone_entails(op: BinaryOp, bound: &Value, zone: &ColumnZone) -> bool {
    if zone.null_present() {
        return false;
    }
    let Some((min, max)) = zone.min_max() else {
        return false;
    };
    let cmp = |a: &Value, b: &Value| a.compare(b);
    match op {
        BinaryOp::Gt => matches!(cmp(min, bound), Some(Ordering::Greater)),
        BinaryOp::Gte => matches!(cmp(min, bound), Some(Ordering::Greater | Ordering::Equal)),
        BinaryOp::Lt => matches!(cmp(max, bound), Some(Ordering::Less)),
        BinaryOp::Lte => matches!(cmp(max, bound), Some(Ordering::Less | Ordering::Equal)),
        BinaryOp::Eq => {
            matches!(cmp(min, bound), Some(Ordering::Equal))
                && matches!(cmp(max, bound), Some(Ordering::Equal))
        }
        BinaryOp::Neq => matches!(
            (cmp(max, bound), cmp(min, bound)),
            (Some(Ordering::Less), _) | (_, Some(Ordering::Greater))
        ),
        _ => false,
    }
}

/// Whether the zone's bounds are the group's values, so a min or max may
/// fold them: a string zone's bounds are the writer's `bounded_min`/
/// `bounded_max` truncation (64 bytes, a lower and an upper bound), not the
/// values and indistinguishable from exact ones, so a min or max over a
/// string key declines and the group is decoded. A count reads only the
/// predicate, never the bound, so it still folds.
fn zone_bounds_are_values(agg_specs: &[AggSpec], zone: &ColumnZone) -> bool {
    let folds_extreme = agg_specs.iter().any(|spec| {
        matches!(
            spec,
            AggSpec::MinNodeProp { .. } | AggSpec::MaxNodeProp { .. }
        )
    });
    !folds_extreme
        || !matches!(
            zone.min_max(),
            Some((Value::String(_), _)) | Some((_, Value::String(_)))
        )
}

/// Fold one zone-entailed group into the ungrouped accumulators without
/// decoding a column.
fn fold_zone(
    accs: &mut [AggAccum],
    agg_specs: &[AggSpec],
    rows: usize,
    zone: &ColumnZone,
    graph: &ExecGraph<'_>,
    retained: &mut RetainedTotal,
) -> Result<()> {
    for (idx, spec) in agg_specs.iter().enumerate() {
        match spec {
            AggSpec::CountStar => add_count_star(&mut accs[idx], rows),
            AggSpec::CountNode { .. } | AggSpec::CountNodeProp { .. } => {
                add_count(&mut accs[idx], rows)
            }
            AggSpec::MinNodeProp { .. } => {
                if let Some((min, _)) = zone.min_max() {
                    accs[idx].offer_val(graph, min, retained)?;
                }
            }
            AggSpec::MaxNodeProp { .. } => {
                if let Some((_, max)) = zone.min_max() {
                    accs[idx].offer_val(graph, max, retained)?;
                }
            }
            _ => unreachable!("the zone plan admits only zone-computable aggregates"),
        }
    }
    #[cfg(test)]
    note_peak_retained(retained.total());
    Ok(())
}

fn add_count_star(acc: &mut AggAccum, rows: usize) {
    if let AggAccum::CountStar(count) = acc {
        *count += rows as i64;
    }
}

fn add_count(acc: &mut AggAccum, rows: usize) {
    if let AggAccum::Count(count) = acc {
        *count += rows as i64;
    }
}

/// Admit a row group's candidate ids through the node's label and predicate
/// program, returning the survivor ids.
fn admit_bucket(
    ctx: ExecCtx<'_>,
    filter: &mut PreparedNodeFilter<'_>,
    ids: &[NodeId],
) -> Result<Vec<NodeId>> {
    let mut survivors = Vec::new();
    for chunk in ids.chunks(BATCH_ROWS) {
        let mut mask = SelectionMask::all_set(chunk.len());
        filter.filter_batch(ctx, chunk, &mut mask)?;
        for (position, &id) in chunk.iter().enumerate() {
            if mask.is_set(position) {
                survivors.push(id);
            }
        }
    }
    Ok(survivors)
}

/// Encode the grouping keys over the survivor ids: one dictionary per key.
fn key_codes(
    graph: &ExecGraph<'_>,
    key_specs: &[KeySpec],
    survivor_ids: &[NodeId],
) -> Result<Vec<KeyCodes>> {
    let mut out = Vec::with_capacity(key_specs.len());
    for spec in key_specs {
        match spec {
            KeySpec::Node(_) => {
                let mut index = HashMap::new();
                let mut codes = Vec::with_capacity(survivor_ids.len());
                let mut ids = Vec::new();
                for &id in survivor_ids {
                    let code = match index.get(&id) {
                        Some(&code) => code,
                        None => {
                            let code = ids.len() as u32;
                            index.insert(id, code);
                            ids.push(id);
                            code
                        }
                    };
                    codes.push(code);
                }
                out.push(KeyCodes::Node { ids, codes });
            }
            KeySpec::NodeProp(_, token) => {
                let name = token.0.to_string();
                let column =
                    graph
                        .base()
                        .columnar_scan_column(&name, survivor_ids, graph.snapshot_ts())?;
                let Some(column) = column else {
                    return Err(Error::storage(
                        "the column source declined a uniformly promoted grouping key",
                    ));
                };
                out.push(KeyCodes::Prop(KeyDictionary::of(&column)));
            }
            KeySpec::Rel(_) => {
                return Err(Error::semantic(
                    "a relationship key has no columnar aggregate path",
                ))
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn fold_row(
    graph: &ExecGraph<'_>,
    agg_specs: &[AggSpec],
    key_codes: &[KeyCodes],
    decoded: &[Option<Column>],
    agg_slots: &[Option<usize>],
    codes: &[u32],
    id: NodeId,
    row: usize,
    store: &mut Store,
    local: &mut HashMap<Vec<u32>, usize>,
    retained: &mut RetainedTotal,
) -> Result<()> {
    let accs = match &mut *store {
        Store::Ungrouped(accs) => accs,
        Store::Grouped(groups) => {
            let group_index = match local.get(codes).copied() {
                Some(index) => index,
                None => {
                    let key_values: Vec<Value> = key_codes
                        .iter()
                        .zip(codes)
                        .map(|(codes, &code)| codes.value(code, graph))
                        .collect();
                    let group_keys: Vec<GroupKey> = key_values.iter().map(GroupKey::new).collect();
                    let slots = groups.len();
                    let key_slots = key_values.len();
                    let index = match groups.entry(group_keys) {
                        Entry::Occupied(entry) => entry.index(),
                        Entry::Vacant(entry) => {
                            let index = entry.index();
                            retained.add_group_landing(
                                graph,
                                slots,
                                entry.key(),
                                key_slots,
                                SeatShape::of::<AggAccum>(agg_specs.len()),
                            )?;
                            let fresh: Vec<AggAccum> =
                                agg_specs.iter().map(AggAccum::new).collect();
                            entry.insert((key_values, fresh));
                            index
                        }
                    };
                    local.insert(codes.to_vec(), index);
                    index
                }
            };
            &mut groups
                .get_index_mut(group_index)
                .expect("a local code tuple names a landed group")
                .1
                 .1
        }
    };
    offer_row(
        graph, agg_specs, decoded, agg_slots, id, row, accs, retained,
    )?;
    #[cfg(test)]
    note_peak_retained(retained.total());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn offer_row(
    graph: &ExecGraph<'_>,
    agg_specs: &[AggSpec],
    decoded: &[Option<Column>],
    agg_slots: &[Option<usize>],
    id: NodeId,
    row: usize,
    accs: &mut [AggAccum],
    retained: &mut RetainedTotal,
) -> Result<()> {
    for (idx, spec) in agg_specs.iter().enumerate() {
        match spec {
            AggSpec::CountStar => add_count_star(&mut accs[idx], 1),
            AggSpec::CountNode { .. } => accs[idx].offer_node(graph, id, retained)?,
            AggSpec::CountNodeProp { .. }
            | AggSpec::SumNodeProp { .. }
            | AggSpec::MinNodeProp { .. }
            | AggSpec::MaxNodeProp { .. } => {
                let slot = agg_slots[idx].expect("a property aggregate decoded its column");
                let column = decoded[slot]
                    .as_ref()
                    .expect("a property aggregate's slot holds its column");
                let value = column.value_at(row);
                accs[idx].offer_val(graph, &value, retained)?;
            }
            _ => unreachable!("the fold gate admits only the supported aggregates"),
        }
    }
    Ok(())
}

fn finish(output: &FoldOutput<'_>, ranks: &[Rank], store: Store) -> Result<Vec<Row>> {
    match store {
        Store::Ungrouped(accs) => {
            let vals: Result<Vec<Value>> = accs.into_iter().map(AggAccum::finish).collect();
            let vals = vals?;
            Ok(vec![project_ranked_row(output.items, ranks, &[], |agg| {
                vals[agg].clone()
            })])
        }
        Store::Grouped(groups) => {
            let mut rows = Vec::with_capacity(groups.len());
            for (_, (key_vals, accs)) in groups {
                let vals: Result<Vec<Value>> = accs.into_iter().map(AggAccum::finish).collect();
                let vals = vals?;
                rows.push(project_ranked_row(output.items, ranks, &key_vals, |agg| {
                    vals[agg].clone()
                }));
            }
            Ok(rows)
        }
    }
}
