//! The agent-native plan projection (`relate.plan/v1`, LABS-370): the
//! engine's plan wire form projected onto the stable, snake_case schema
//! our own bindings hand out — real numbers, no `args` nesting, warnings
//! carrying the engine's remedy-bearing notifications.
//!
//! This is *our* API dialect, deliberately distinct from the Neo4j-facing
//! projection the Bolt and HTTP surfaces emit (ADR-0357, ADR-0365), which
//! mirrors Neo4j's own node shape for its tooling. Both read the same
//! engine wire form through the one typed accessor
//! ([`plan_node_wire`](crate::wire::plan_node_wire)); neither re-matches
//! the raw map.
//!
//! Schema stability: the document carries its `schema` identifier
//! (`relate.plan/v1`); a breaking shape change bumps the version and
//! ships its own ADR. Fields are added, never renamed in place.

use serde_json::{json, Map, Value};

use super::notification_wire::notification_fields;
use crate::wire::Notification;
use crate::wire::{plan_node_wire, PlanMetricsWire, PlanNodeWire};
use crate::CypherValue;

/// The schema identifier every projected document carries.
pub const SCHEMA: &str = "relate.plan/v1";

/// Project a plan wire tree (the engine's `PlanNode::to_value()` form)
/// into the agent-native document, as a `serde_json::Value` — the surface
/// serializes it, exactly as it does the sibling wire documents
/// (`stats_to_wire_json`, `notifications_to_wire_json`).
///
/// `statement` is the planned statement as echoed (`None` for a
/// hand-built tree); `notifications` is the result's remedy-bearing
/// notification list (ADR-0363), joined into each node's `warnings` by the
/// operator id the engine stamps — so an agent reads the diagnosis and the
/// action beside it. `profiled` is derived from the walked tree itself —
/// any node carrying runtime metrics makes it a `PROFILE` tree — so the
/// top-level flag can never contradict the per-node `actual` objects.
///
/// # Panics
///
/// Panics when the value is not a plan wire tree — the same contract
/// [`plan_node_wire`] enforces (a wire break is an engine bug, never
/// silently dropped) — and when an operator-scoped notification stamps an
/// id no walked node carries, so a warning can never vanish from the
/// document.
pub fn plan_document(
    tree: &CypherValue,
    statement: Option<&str>,
    notifications: &[Notification],
) -> Value {
    // The subtree totals, one pass over the tree (the one map every
    // node's `total_time_ms` reads — the same spelling the table's walk
    // uses, never a second fold).
    let totals = crate::wire::plan_subtree_totals(tree);
    // The flat notification list, indexed by operator id in one pass: each
    // node's `warnings` is then a lookup, never a re-scan of the whole list
    // per node.
    let warnings_by_operator = operator_warnings(notifications);
    let operator_scoped = warnings_by_operator.values().map(Vec::len).sum::<usize>();
    // The one walk: `node_json` validates each node once (through the
    // typed accessor) and reports whether its subtree carries runtime
    // metrics, which is exactly `profiled` — never a second pass and never
    // a caller-supplied flag that could disagree with the `actual` objects.
    // It also counts the notifications that joined a node.
    let mut joined = 0;
    let (root, profiled) = node_json(
        &plan_node_wire(tree),
        &totals,
        &warnings_by_operator,
        &mut joined,
    );
    // Every operator-scoped notification belongs to a node of the walked
    // tree; a stamp that matches no node (or matches two) is a
    // wire-contract break that fails loudly, never a warning silently
    // dropped from the document.
    assert_eq!(
        joined, operator_scoped,
        "every operator-scoped notification joins exactly one plan node (ADR-0363, ADR-0381): \
         {operator_scoped} stamped, {joined} joined"
    );
    json!({
        "schema": SCHEMA,
        "profiled": profiled,
        "statement": statement,
        "root": root,
    })
}

/// The flat notification list grouped by the operator id each entry
/// stamps — built in one pass, the index every node's `warnings` lookup
/// reads. Statement-scoped entries (no operator id) have no node to join.
fn operator_warnings(notifications: &[Notification]) -> crate::IndexMap<usize, Vec<&Notification>> {
    let mut by_operator: crate::IndexMap<usize, Vec<&Notification>> = crate::IndexMap::new();
    for notification in notifications {
        if let Some(operator_id) = notification.operator_id() {
            by_operator
                .entry(operator_id)
                .or_default()
                .push(notification);
        }
    }
    by_operator
}

/// One operator node's document: the display facts, the estimate, the
/// runtime metrics when the tree is profiled, the typed warnings, and the
/// children — each read from the validated typed view, never a raw match.
/// One node's document plus whether its subtree carries runtime metrics
/// (the fact `profiled` is derived from, reported by the same walk).
fn node_json(
    node: &PlanNodeWire<'_>,
    totals: &crate::IndexMap<i64, i64>,
    warnings_by_operator: &crate::IndexMap<usize, Vec<&Notification>>,
    joined: &mut usize,
) -> (Value, bool) {
    // The children walk first: each child reports whether its subtree
    // carries runtime metrics (the fact `profiled` derives from), by the
    // same single walk.
    let mut profiled = node.metrics.is_some();
    let children: Vec<Value> = node
        .children
        .iter()
        .map(|child| {
            let (child_json, child_profiled) =
                node_json(&plan_node_wire(child), totals, warnings_by_operator, joined);
            profiled |= child_profiled;
            child_json
        })
        .collect();
    // LABS-448: the arm's iteration count — the input clause's rows (the
    // child operator's `Rows`, the number the table shows one cell up),
    // named here for consumers that do not walk children. `None` when the
    // node has no input child (the statement's seed row).
    let loops = node.input_rows();
    let mut out = Map::new();
    out.insert("operator".to_string(), json!(node.operator_type));
    out.insert("details".to_string(), json!(node.details));
    out.insert(
        "identifiers".to_string(),
        Value::Array(node.identifiers.iter().map(|name| json!(name)).collect()),
    );
    out.insert("estimated_rows".to_string(), json!(node.estimated_rows));
    out.insert(
        "estimate_provenance".to_string(),
        json!(node.estimate_provenance.map(|p| p.as_str())),
    );
    out.insert(
        "actual".to_string(),
        match &node.metrics {
            Some(metrics) => {
                // The bundle — the one pairing helper in wire, the same
                // spelling the table's walk reads, never a second fold or
                // a re-stated contract here.
                let facts = crate::wire::profiled_facts(*metrics, totals, node.id);
                actual_json(&facts.metrics, facts.total_time_ns, loops)
            }
            None => Value::Null,
        },
    );
    // Virtual plan operators: a display-only fused child names its fused
    // parent operator's id and, on a PROFILE seek step, its own measured
    // pair; both are always present, `null` on every real operator — the
    // document's one absence spelling. A fused child's `actual` stays
    // `null`: the clause's totals are the parent's.
    let (fused_into, fused_metrics) = fused_fields(node);
    out.insert("fused_into".to_string(), fused_into);
    out.insert("fused_metrics".to_string(), fused_metrics);
    // REL8-2047: a batched `CALL { … } IN TRANSACTIONS` body subtree's
    // root names its `CallSubquery` parent operator's id — always present,
    // `null` on every node of the statement's own pipeline (the same one
    // absence spelling as `fused_into`), so a consumer can tell a body
    // operator from the pipeline's data-flow child.
    out.insert(
        "body_of".to_string(),
        node.body_of.map_or(Value::Null, |parent| json!(parent)),
    );
    out.insert("children".to_string(), Value::Array(children));
    // The operator's warnings: the remedy-bearing notifications raised for
    // it (ADR-0363), looked up by the operator id the engine stamps — the
    // diagnosis and the actionable remedy beside it, which is what makes
    // the document agent-actionable. Each warning is the canonical
    // notification projection minus the join key the node already scopes,
    // so the two spellings cannot drift. Always present, `[]` when none:
    // one absence spelling in the document.
    //
    // The id is widened once, through the typed accessor: a malformed id
    // fails there even when the result carries no notification to join.
    let operator_id = node.operator_id();
    let warnings = warnings_by_operator
        .get(&operator_id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    *joined += warnings.len();
    out.insert(
        "warnings".to_string(),
        Value::Array(
            warnings
                .iter()
                .map(|notification| Value::Object(notification_fields(notification)))
                .collect(),
        ),
    );
    (Value::Object(out), profiled)
}

/// The fused-child pair of a node's document: the parent operator's id and
/// the seek step's measured `{seek_ms, node_reads}`. Each is `null` where
/// the node carries none — every real operator, and a hop step's metrics.
fn fused_fields(node: &PlanNodeWire<'_>) -> (Value, Value) {
    match node.fused {
        Some(fused) => (
            json!(fused.parent),
            fused.metrics.map_or(Value::Null, |m| {
                json!({
                    "seek_ms": crate::wire::time_ns_ms(m.seek_ns),
                    "node_reads": m.node_reads,
                })
            }),
        ),
        None => (Value::Null, Value::Null),
    }
}

/// The runtime metrics of a profiled node: rows, the operator's own time
/// in milliseconds (through the wire's one conversion), the subtree total
/// of that time (cumulative vs self — the node plus every descendant, the
/// cost of the sub-pipeline it heads), store accesses, the read-kind mix,
/// and the walk's chosen start when the operator walked one.
fn actual_json(metrics: &PlanMetricsWire, subtree_ns: i64, loops: Option<u64>) -> Value {
    let mut out = Map::new();
    out.insert("rows".to_string(), json!(metrics.rows));
    out.insert(
        "time_ms".to_string(),
        json!(crate::wire::time_ns_ms(metrics.time_ns)),
    );
    out.insert(
        "total_time_ms".to_string(),
        json!(crate::wire::time_ns_ms(subtree_ns)),
    );
    out.insert("db_hits".to_string(), json!(metrics.db_hits));
    // LABS-448: the phase times behind the read kinds — the seek (the
    // candidate resolution and admission `node_reads` counts) and the walk
    // (the relationship traversal `hops`/`neighbor_walks` count),
    // inclusive of a multi-element pattern's nested phases. The kinds
    // themselves stay where they are; the phases add only the time
    // attribution, never a second spelling of a count.
    out.insert(
        "seek_ms".to_string(),
        json!(crate::wire::time_ns_ms(metrics.phases.seek_ns)),
    );
    out.insert(
        "walk_ms".to_string(),
        json!(crate::wire::time_ns_ms(metrics.phases.walk_ns)),
    );
    // LABS-448: the arm's iteration count — always present, `null` when
    // the node has no input child (the seed row), the one absence
    // spelling the document uses.
    out.insert("loops".to_string(), json!(loops));
    out.insert("memory_bytes".to_string(), json!(metrics.memory_bytes));
    // ADR-0463: expression allocation bytes, beside the row-materialization
    // bytes — the two allocation facts PROFILE reports separately.
    out.insert(
        "expression_built_bytes".to_string(),
        json!(metrics.expression_built_bytes),
    );
    out.insert("hops".to_string(), json!(metrics.reads.hops));
    out.insert(
        "neighbor_walks".to_string(),
        json!(metrics.reads.neighbor_walks),
    );
    out.insert("node_reads".to_string(), json!(metrics.reads.node_reads));
    // ADR-0468 (LABS-359): whether the operator ran the batch
    // scan/filter/project chain over `Chunk` — always present, `false`
    // on every operator the chain declined, so a consumer never faces a
    // missing-key rule.
    out.insert("batched".to_string(), json!(metrics.batched));
    // LABS-645: the batch filter's zone skips — always present, `0` on
    // every operator that skipped nothing, the same never-missing-key
    // rule.
    out.insert("zone_skips".to_string(), json!(metrics.zone_skips));
    let frontier = actual_frontier(metrics);
    out.insert("frontier".to_string(), frontier.counters);
    out.insert("frontier_decline".to_string(), frontier.decline);
    if let Some(memo) = actual_memo(metrics) {
        out.insert("memo".to_string(), memo);
    }
    if let Some(in_tx) = actual_in_tx(metrics) {
        out.insert("in_tx".to_string(), in_tx);
    }
    insert_operator_counters(&mut out, metrics);
    let walk = actual_start_kernel(metrics);
    out.insert("start".to_string(), walk.start);
    out.insert("kernel".to_string(), walk.kernel);
    Value::Object(out)
}

/// ADR-0478: the frontier family's run counters — always present as the
/// nested set, all zeros on every operator the family declined, the
/// document's never-missing-key rule. The NFA rung's own facts ride the
/// same object (ADR-0516): the cells, the rule memo's hits and misses,
/// the admission asks by verdict, and the budget fraction the rule's work
/// spent. The run-time decline is always present too, `null` when the rung
/// never declined.
fn actual_frontier(metrics: &PlanMetricsWire) -> ActualFrontier {
    let group = json!({
        "edge_visits": metrics.frontier.edge_visits,
        "levels": metrics.frontier.levels,
        "endpoints": metrics.frontier.endpoints,
        "cells": metrics.frontier.cells,
        "memo_hits": metrics.frontier.memo_hits,
        "memo_misses": metrics.frontier.memo_misses,
        "representative_proofs": metrics.frontier.representative_proofs,
        "search_proven": metrics.frontier.search_proven,
        "search_disproven": metrics.frontier.search_disproven,
        "declined_exhausted": metrics.frontier.declined_exhausted,
        "budget_fraction": metrics.frontier.budget_fraction,
    });
    ActualFrontier {
        counters: group,
        decline: json!(metrics.frontier_decline),
    }
}

/// The frontier group's two document entries, named so the pairing is the
/// type's rather than the call site's destructuring order.
struct ActualFrontier {
    counters: Value,
    decline: Value,
}

/// ADR-0654: the expression-memo counters — unlike the always-present
/// groups, present only when a memo was probed on the node (the plan
/// wire's presence-only rule), so a memo-free plan carries no `memo` key.
/// `bytes` is the memo tables' allocation, never part of `memory_bytes`;
/// `kinds` is non-empty on the root only.
fn actual_memo(metrics: &PlanMetricsWire) -> Option<Value> {
    let memo = metrics.memo?;
    let mut group = json!({
        "probes": memo.probes,
        "hits": memo.hits,
        "inserts": memo.inserts,
        "refused": memo.refused,
        "bytes": memo.bytes,
        "disabled_count": memo.disabled_count,
    });
    if !memo.kinds.is_empty() {
        group["kinds"] = json!(memo.kinds.names().collect::<Vec<_>>());
    }
    Some(group)
}

/// REL8-2047: the `CALL { … } IN TRANSACTIONS` batch facts — present only
/// when the arm ran batches (the memo group's presence-only rule), so a
/// plan with no batched call carries no `in_tx` key.
fn actual_in_tx(metrics: &PlanMetricsWire) -> Option<Value> {
    if !metrics.intx.ran() {
        return None;
    }
    let intx = &metrics.intx;
    Some(json!({
        "batches": intx.batches,
        "committed": intx.committed,
        "rolled_back": intx.rolled_back,
        "peak_input_rows_bytes": intx.peak_input_rows_bytes,
        "peak_output_rows_bytes": intx.peak_output_rows_bytes,
        "peak_scratch_bytes": intx.peak_scratch_bytes,
        "peak_wal_bytes": intx.peak_wal_bytes,
    }))
}

/// The operator-specific counter groups, each present only when its
/// operator ran on the node (the memo and `in_tx` presence rule, one
/// `ran()` per wire group): the vector scans by serving path (ADR-0705),
/// the bound-both-ends ExpandInto probes, and the HashJoin / SemiMasker
/// SIP facts. A node that ran none carries none of the three keys.
fn insert_operator_counters(out: &mut Map<String, Value>, metrics: &PlanMetricsWire) {
    let (scan, probe, join) = (metrics.vector_scan, metrics.expand_into, metrics.hash_join);
    let groups = [
        (
            "vector_scan",
            scan.ran(),
            json!({"matrix": scan.matrix, "value_scan": scan.value_scan}),
        ),
        (
            "expand_into",
            probe.ran(),
            json!({"probes": probe.probes, "reversed": probe.reversed}),
        ),
        (
            "hash_join",
            join.ran(),
            json!({
                "build_rows": join.build_rows,
                "probe_rows": join.probe_rows,
                "semi_mask_rejected": join.semi_mask_rejected,
            }),
        ),
    ];
    for (key, ran, group) in groups {
        if ran {
            out.insert(key.to_string(), group);
        }
    }
}

/// The walk's chosen start (always present, `null` when the operator
/// walked no pattern) and the rung that served its `MATCH` walk (LABS-1117,
/// always present, `null` when no rung served it) — the document's one
/// absence spelling for both.
fn actual_start_kernel(metrics: &PlanMetricsWire) -> ActualWalk {
    let start = match &metrics.start {
        Some(start) => json!({
            "element": start.element,
            "backward": start.backward,
            "reason": start.reason,
        }),
        None => Value::Null,
    };
    let kernel = match metrics.kernel {
        Some(rung) => json!({"rung": rung.as_str(), "hops": rung.hops()}),
        None => Value::Null,
    };
    ActualWalk { start, kernel }
}

/// The walk's two document entries, named for the same reason as
/// [`ActualFrontier`].
struct ActualWalk {
    start: Value,
    kernel: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::plan_test_fixtures::{plan_seek_wire_node, plan_wire_node};

    /// The drift guard (parity rule): every `PlanMetricsWire` field is
    /// either a rendered `actual` key or a named presence group, so a
    /// metric group added to the wire without a `relate.plan/v1` spelling
    /// fails here. The exhaustive destructure refuses to compile on a new
    /// field until it is listed; the populated render proves each listed
    /// group reaches the document.
    #[test]
    fn actual_renders_every_metric_group() {
        use crate::wire::{
            PlanExpandIntoWire, PlanHashJoinWire, PlanInTxWire, PlanMemoWire, PlanVectorScanWire,
        };
        let metrics = PlanMetricsWire {
            memo: Some(PlanMemoWire {
                probes: 1,
                ..PlanMemoWire::default()
            }),
            intx: PlanInTxWire {
                batches: 1,
                ..PlanInTxWire::default()
            },
            expand_into: PlanExpandIntoWire {
                probes: 2,
                reversed: 1,
            },
            hash_join: PlanHashJoinWire {
                build_rows: 3,
                probe_rows: 4,
                semi_mask_rejected: 5,
            },
            vector_scan: PlanVectorScanWire {
                matrix: 6,
                value_scan: 7,
            },
            ..PlanMetricsWire::default()
        };
        // Every wire field, named: a new one is a compile error here.
        let PlanMetricsWire {
            rows: _,
            time_ns: _,
            db_hits: _,
            memory_bytes: _,
            expression_built_bytes: _,
            reads: _,
            phases: _,
            start: _,
            kernel: _,
            batched: _,
            zone_skips: _,
            frontier: _,
            frontier_decline: _,
            memo: _,
            intx: _,
            expand_into: _,
            hash_join: _,
            vector_scan: _,
        } = metrics;
        let actual = actual_json(&metrics, 0, None);
        let mut keys: Vec<&str> = actual
            .as_object()
            .expect("actual is an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut expected = vec![
            "rows",
            "time_ms",
            "total_time_ms",
            "db_hits",
            "seek_ms",
            "walk_ms",
            "loops",
            "memory_bytes",
            "expression_built_bytes",
            "hops",
            "neighbor_walks",
            "node_reads",
            "batched",
            "zone_skips",
            "frontier",
            "frontier_decline",
            "start",
            "kernel",
            "memo",
            "in_tx",
            "vector_scan",
            "expand_into",
            "hash_join",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(actual["vector_scan"], json!({"matrix": 6, "value_scan": 7}));
        assert_eq!(actual["expand_into"], json!({"probes": 2, "reversed": 1}));
        assert_eq!(
            actual["hash_join"],
            json!({"build_rows": 3, "probe_rows": 4, "semi_mask_rejected": 5})
        );
        // Presence rule: a node that ran none of the three carries none.
        let bare = actual_json(&PlanMetricsWire::default(), 0, None);
        for key in ["vector_scan", "expand_into", "hash_join", "memo", "in_tx"] {
            assert!(bare.get(key).is_none(), "{key} is presence-only");
        }
    }

    #[test]
    fn actual_carries_the_subtree_total() {
        let scan = plan_wire_node("NodeByLabelScan", 1, Some(3_000_000), vec![]);
        let root = plan_wire_node("ProduceResults", 0, Some(10_000_000), vec![scan]);
        let doc = plan_document(&root, Some("MATCH (n) RETURN n"), &[]);
        assert_eq!(doc["profiled"], true);
        assert_eq!(
            doc["root"]["actual"]["time_ms"], 10.0,
            "the root's own time renders in milliseconds"
        );
        assert_eq!(
            doc["root"]["actual"]["total_time_ms"], 13.0,
            "the root's total covers itself plus the scan: 10 + 3 = 13 ms"
        );
        let child = &doc["root"]["children"][0];
        assert_eq!(
            child["actual"]["total_time_ms"], 3.0,
            "a leaf's total equals its own time"
        );
        // An unprofiled tree: no actual, no fabricated total.
        let explain = plan_document(
            &plan_wire_node("ProduceResults", 0, None, vec![]),
            Some("RETURN 1"),
            &[],
        );
        assert!(explain["root"]["actual"].is_null());
    }

    /// The phases and loops (LABS-448): `seek_ms`/`walk_ms` render the
    /// phase times beside the kinds they attribute (the kinds stay where
    /// they are — the phases add only the time, never a second count),
    /// and `loops` names the input clause's rows for consumers that do
    /// not walk children (`null` at the root, the seed row).
    #[test]
    fn actual_carries_the_phase_times_and_loops() {
        let scan = plan_wire_node("NodeByLabelScan", 1, Some(3_000_000), vec![]);
        let root = plan_wire_node("ProduceResults", 0, Some(10_000_000), vec![scan]);
        let doc = plan_document(&root, Some("MATCH (n) RETURN n"), &[]);
        // The fixture emits zero phases: the fields render, always
        // present, zeros rather than absences.
        assert_eq!(doc["root"]["actual"]["seek_ms"], 0.0);
        assert_eq!(doc["root"]["actual"]["walk_ms"], 0.0);
        // The root's loops is its input child's rows (the scan produced
        // one); the scan itself has no input child (the seed row), so its
        // loops is null — the one absence spelling.
        assert_eq!(doc["root"]["actual"]["loops"], 1, "the scan's rows");
        let child = &doc["root"]["children"][0];
        assert!(child["actual"]["loops"].is_null());
    }

    /// ADR-0654: `actual.memo` is present only where the node carries the
    /// group, snake_case with numbers as numbers, `kinds` on the root.
    #[test]
    fn actual_carries_the_memo_group_only_when_used() {
        use crate::wire::plan_keys;
        let scan = plan_wire_node("NodeByLabelScan", 1, Some(3_000_000), vec![]);
        let mut root = plan_wire_node("ProduceResults", 0, Some(10_000_000), vec![scan]);
        let doc = plan_document(&root, Some("MATCH (n) RETURN n"), &[]);
        assert!(doc["root"]["actual"].get("memo").is_none());
        let CypherValue::Map(node) = &mut root else {
            unreachable!()
        };
        let Some(CypherValue::Map(args)) = node.get_mut(plan_keys::ARGS) else {
            unreachable!()
        };
        for (key, value) in [
            (plan_keys::MEMO_PROBES, 100),
            (plan_keys::MEMO_HITS, 90),
            (plan_keys::MEMO_INSERTS, 10),
            (plan_keys::MEMO_REFUSED, 0),
            (plan_keys::MEMO_BYTES, 1024),
            (plan_keys::MEMO_DISABLED_COUNT, 1),
        ] {
            args.insert(key.to_string(), CypherValue::Int(value));
        }
        args.insert(
            plan_keys::MEMO_KINDS.to_string(),
            CypherValue::List(vec![CypherValue::Str("datetime".into())]),
        );
        let doc = plan_document(&root, Some("MATCH (n) RETURN n"), &[]);
        assert_eq!(
            doc["root"]["actual"]["memo"],
            json!({"probes": 100, "hits": 90, "inserts": 10, "refused": 0,
                   "bytes": 1024, "disabled_count": 1, "kinds": ["datetime"]})
        );
        assert!(doc["root"]["children"][0]["actual"].get("memo").is_none());
    }

    #[test]
    fn projects_the_document_shape() {
        let doc = plan_document(
            &plan_wire_node("ProduceResults", 0, None, vec![]),
            Some("RETURN 1"),
            &[],
        );
        assert_eq!(doc["schema"], SCHEMA);
        assert_eq!(doc["profiled"], false);
        assert_eq!(doc["root"]["operator"], "ProduceResults");
        assert_eq!(doc["root"]["identifiers"][0], "name");
        assert!(
            doc["root"]["warnings"].is_array(),
            "warnings always present"
        );
        assert!(doc["root"]["actual"].is_null());
    }

    /// ADR-0486: the index-seek operators project into the agent document
    /// like every other operator — the name, the seek-line details and the
    /// seek's own count riding `estimated_rows`, no operator-specific
    /// projection anywhere in the document.
    #[test]
    fn the_seek_operators_project_into_the_document() {
        let seek = plan_seek_wire_node(
            "NodeIndexSeekByRange",
            "RANGE INDEX n:User(age) WHERE age > 5, WHERE filter",
            5,
            1,
        );
        let root = plan_wire_node("ProduceResults", 0, None, vec![seek]);
        let doc = plan_document(&root, Some("MATCH (n:User) WHERE n.age > 5 RETURN n"), &[]);
        let node = &doc["root"]["children"][0];
        assert_eq!(node["operator"], "NodeIndexSeekByRange");
        assert_eq!(
            node["details"],
            "RANGE INDEX n:User(age) WHERE age > 5, WHERE filter"
        );
        assert_eq!(node["estimated_rows"], 5);
        assert!(
            node["actual"].is_null(),
            "an EXPLAIN-shaped seek node carries no metrics"
        );
    }

    /// Virtual plan operators: a fused seek child projects its parent id
    /// and its own measured pair; every real operator reads `null` for
    /// both, and the child's `actual` stays `null`.
    #[test]
    fn a_fused_child_projects_its_parent_and_seek_pair() {
        use crate::wire::plan_test_fixtures::fused_seek_wire_node;

        let child = fused_seek_wire_node(2, 1, 2_000_000, 3);
        let parent = plan_wire_node("NodeIndexSeek", 1, None, vec![child]);
        let doc = plan_document(
            &plan_wire_node("ProduceResults", 0, None, vec![parent]),
            None,
            &[],
        );
        let parent = &doc["root"]["children"][0];
        assert!(parent["fused_into"].is_null());
        assert!(parent["fused_metrics"].is_null());
        let child = &parent["children"][0];
        assert_eq!(child["fused_into"], 1);
        assert_eq!(child["fused_metrics"]["seek_ms"], 2.0);
        assert_eq!(child["fused_metrics"]["node_reads"], 3);
        assert!(child["actual"].is_null());
    }

    #[test]
    fn node_warnings_are_the_canonical_notification_projection() {
        use crate::wire::{notification_keys, notification_to_wire_json, NotificationKind};

        let notification =
            Notification::new(NotificationKind::CartesianProduct, "no join predicate")
                .with_operator_id(1);
        let tree = plan_wire_node(
            "ProduceResults",
            0,
            None,
            vec![plan_wire_node("CartesianProduct", 1, None, vec![])],
        );
        let doc = plan_document(
            &tree,
            Some("MATCH (a), (b) RETURN a, b"),
            std::slice::from_ref(&notification),
        );

        let warning = &doc["root"]["children"][0]["warnings"][0];
        let mut canonical = notification_to_wire_json(&notification);
        canonical
            .as_object_mut()
            .expect("the canonical notification is an object")
            .remove(notification_keys::OPERATOR_ID);
        assert_eq!(
            *warning, canonical,
            "the node warning is the canonical notification object minus the join key"
        );
        assert!(
            warning.get(notification_keys::OPERATOR_ID).is_none(),
            "the node scopes the operator, so the join key is not repeated"
        );
        assert_eq!(doc["root"]["warnings"], json!([]));
    }

    #[test]
    #[should_panic(expected = "plan wire Id is non-negative")]
    fn negative_operator_id_is_a_loud_wire_break() {
        let tree = plan_wire_node("ProduceResults", -1, None, vec![]);
        let _ = plan_document(&tree, Some("RETURN 1"), &[]);
    }

    #[test]
    #[should_panic(expected = "every operator-scoped notification joins exactly one plan node")]
    fn an_unjoined_operator_notification_is_a_loud_wire_break() {
        use crate::wire::NotificationKind;

        let notification =
            Notification::new(NotificationKind::CartesianProduct, "no join predicate")
                .with_operator_id(7);
        let tree = plan_wire_node("ProduceResults", 0, None, vec![]);
        let _ = plan_document(&tree, Some("RETURN 1"), &[notification]);
    }
}
