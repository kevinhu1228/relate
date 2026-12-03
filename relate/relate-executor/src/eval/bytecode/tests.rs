use std::collections::BTreeMap;
use std::sync::Arc;

use relate_core::{NodeId, Value};
use relate_ir::{BinaryOp, Expr, UnaryOp};
use relate_names::{NamedToken, SmallName};

use crate::ctx::ExecCtx;
use crate::graph::Graph;
use crate::overlay::ExecGraph;

use super::*;

#[test]
fn selection_mask_empty_and_all_set() {
    let empty = SelectionMask::empty();
    assert_eq!(empty.count_ones(BATCH_ROWS), 0);
    assert_eq!(empty.count_ones(10), 0);
    for i in 0..BATCH_ROWS {
        assert!(!empty.is_set(i));
    }

    for len in [0, 1, 10, 63, 64, 65, 127, 128, 512, 1023, 1024] {
        let mask = SelectionMask::all_set(len);
        assert_eq!(mask.count_ones(len), len);
        assert_eq!(mask.count_ones(BATCH_ROWS), len);
        for i in 0..len {
            assert!(mask.is_set(i), "bit {i} should be set for len {len}");
        }
        for i in len..BATCH_ROWS {
            assert!(!mask.is_set(i), "bit {i} should not be set for len {len}");
        }
    }
}

#[test]
fn selection_mask_set_clear_and_iter() {
    let mut mask = SelectionMask::empty();
    let indices = [0, 1, 63, 64, 65, 127, 128, 255, 256, 511, 512, 1023];
    for &idx in &indices {
        mask.set(idx);
    }
    assert_eq!(mask.count_ones(BATCH_ROWS), indices.len());
    for &idx in &indices {
        assert!(mask.is_set(idx));
    }
    assert!(!mask.is_set(2));
    assert!(!mask.is_set(62));
    assert!(!mask.is_set(66));

    let collected: Vec<usize> = mask.iter_set(BATCH_ROWS).collect();
    assert_eq!(collected, indices);

    // Clear some bits
    mask.clear(0);
    mask.clear(64);
    mask.clear(1023);
    assert_eq!(mask.count_ones(BATCH_ROWS), indices.len() - 3);
    assert!(!mask.is_set(0));
    assert!(!mask.is_set(64));
    assert!(!mask.is_set(1023));

    let remaining: Vec<usize> = mask.iter_set(BATCH_ROWS).collect();
    assert_eq!(remaining, vec![1, 63, 65, 127, 128, 255, 256, 511, 512]);
}

fn make_test_graph() -> (Graph, Vec<NodeId>) {
    let g = Graph::default();
    let mut ids = Vec::new();
    g.begin_write().unwrap();

    // 0: Full record
    let mut p0 = BTreeMap::new();
    p0.insert("age".into(), Value::Int(25));
    p0.insert("score".into(), Value::Int(10));
    p0.insert("min_score".into(), Value::Int(5));
    p0.insert("tag".into(), Value::String(Arc::from("alpha")));
    p0.insert("active".into(), Value::Bool(true));
    ids.push(g.create_node(vec!["Person".into()], p0).unwrap());

    // 1: Lower score
    let mut p1 = BTreeMap::new();
    p1.insert("age".into(), Value::Int(15));
    p1.insert("score".into(), Value::Int(2));
    p1.insert("min_score".into(), Value::Int(8));
    p1.insert("tag".into(), Value::String(Arc::from("beta")));
    p1.insert("active".into(), Value::Bool(false));
    ids.push(g.create_node(vec!["Person".into()], p1).unwrap());

    // 2: Negative numbers
    let mut p2 = BTreeMap::new();
    p2.insert("age".into(), Value::Int(-5));
    p2.insert("score".into(), Value::Int(-10));
    p2.insert("min_score".into(), Value::Int(0));
    p2.insert("tag".into(), Value::String(Arc::from("gamma")));
    p2.insert("active".into(), Value::Bool(true));
    ids.push(g.create_node(vec!["Person".into()], p2).unwrap());

    // 3: Missing tag
    let mut p3 = BTreeMap::new();
    p3.insert("age".into(), Value::Int(30));
    p3.insert("score".into(), Value::Int(5));
    p3.insert("min_score".into(), Value::Int(5));
    p3.insert("active".into(), Value::Bool(true));
    ids.push(g.create_node(vec!["Person".into()], p3).unwrap());

    // 4: Sparse properties
    let mut p4 = BTreeMap::new();
    p4.insert("score".into(), Value::Int(20));
    ids.push(g.create_node(vec!["Person".into()], p4).unwrap());

    // 5: Mixed type: age is string
    let mut p5 = BTreeMap::new();
    p5.insert("age".into(), Value::String(Arc::from("twenty")));
    p5.insert("score".into(), Value::Int(10));
    ids.push(g.create_node(vec!["Person".into()], p5).unwrap());

    g.commit_write();
    (g, ids)
}

fn var_prop(var: &str, prop: &str) -> Expr {
    Expr::Property {
        expr: Box::new(Expr::Variable(var.into())),
        key: prop.into(),
        key_id: relate_names::Token::Unresolved,
    }
}

fn var_tok(var: &str) -> SmallName {
    SmallName::from(var)
}

fn named_tok(key: &str) -> NamedToken {
    (SmallName::from(key), relate_names::Token::Unresolved)
}

fn check_differential(
    g: &Graph,
    ids: &[NodeId],
    code: &NodeBytecode,
    params: &BTreeMap<String, Value>,
) {
    let graph = ExecGraph::read(g);
    let ctx = ExecCtx::new(&graph, params);
    let mut prepared = code.prepare(ctx).unwrap();

    // Scalar evaluation ground truth
    let mut scalar_expected = Vec::with_capacity(ids.len());
    for &id in ids {
        let admits = prepared.admits(ctx, id).unwrap();
        scalar_expected.push(admits);
    }

    // Batch evaluation
    let mut mask = SelectionMask::all_set(ids.len());
    prepared.eval_batch(ctx, ids, &mut mask).unwrap();

    for (i, &expected) in scalar_expected.iter().enumerate() {
        assert_eq!(
            mask.is_set(i),
            expected,
            "differential divergence at node index {i} (id={}): expected {expected}, got {}",
            ids[i],
            mask.is_set(i)
        );
    }
}

#[test]
fn eval_batch_differential_against_scalar_admits() {
    let (g, ids) = make_test_graph();
    let v = var_tok("n");
    let mut params = BTreeMap::new();
    params.insert("thresh".into(), Value::Int(18));

    // 1. Single property comparison: n.age > 20
    let pred1 = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(var_prop("n", "age")),
        right: Box::new(Expr::Int(20)),
    };
    let code1 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred1),
    )
    .unwrap();
    check_differential(&g, &ids, &code1, &params);

    // 2. Negative numbers: n.age < 0
    let pred2 = Expr::Binary {
        op: BinaryOp::Lt,
        left: Box::new(var_prop("n", "age")),
        right: Box::new(Expr::Int(0)),
    };
    let code2 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred2),
    )
    .unwrap();
    check_differential(&g, &ids, &code2, &params);

    // 3. Mirrored comparison: 20 < n.age
    let pred3 = Expr::Binary {
        op: BinaryOp::Lt,
        left: Box::new(Expr::Int(20)),
        right: Box::new(var_prop("n", "age")),
    };
    let code3 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred3),
    )
    .unwrap();
    check_differential(&g, &ids, &code3, &params);

    // 4. String comparison: n.tag = "alpha"
    let pred4 = Expr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(var_prop("n", "tag")),
        right: Box::new(Expr::String("alpha".into())),
    };
    let code4 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred4),
    )
    .unwrap();
    check_differential(&g, &ids, &code4, &params);

    // 5. Two-property comparison on same node: n.score > n.min_score
    let pred5 = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(var_prop("n", "score")),
        right: Box::new(var_prop("n", "min_score")),
    };
    let code5 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred5),
    )
    .unwrap();
    check_differential(&g, &ids, &code5, &params);

    // 6. Boolean OR: n.age > 20 OR n.score < 5
    let pred6 = Expr::Binary {
        op: BinaryOp::Or,
        left: Box::new(Expr::Binary {
            op: BinaryOp::Gt,
            left: Box::new(var_prop("n", "age")),
            right: Box::new(Expr::Int(20)),
        }),
        right: Box::new(Expr::Binary {
            op: BinaryOp::Lt,
            left: Box::new(var_prop("n", "score")),
            right: Box::new(Expr::Int(5)),
        }),
    };
    let code6 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred6),
    )
    .unwrap();
    check_differential(&g, &ids, &code6, &params);

    // 7. Boolean NOT: NOT (n.age <= 20)
    let pred7 = Expr::Unary {
        op: UnaryOp::Not,
        expr: Box::new(Expr::Binary {
            op: BinaryOp::Lte,
            left: Box::new(var_prop("n", "age")),
            right: Box::new(Expr::Int(20)),
        }),
    };
    let code7 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred7),
    )
    .unwrap();
    check_differential(&g, &ids, &code7, &params);

    // 8. Parameter comparison: n.age > $thresh
    let pred8 = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(var_prop("n", "age")),
        right: Box::new(Expr::Parameter("thresh".into())),
    };
    let code8 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred8),
    )
    .unwrap();
    check_differential(&g, &ids, &code8, &params);

    // 9. Multi-property map entries: {age: 25, score: 10}
    let code9 = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        vec![
            (named_tok("age"), &Expr::Int(25)),
            (named_tok("score"), &Expr::Int(10)),
        ],
        std::iter::empty(),
    )
    .unwrap();
    check_differential(&g, &ids, &code9, &params);
}

#[test]
fn eval_batch_respects_uncommitted_write_overlay() {
    let (g, mut ids) = make_test_graph();
    let v = var_tok("n");
    let params = BTreeMap::new();

    // Start a transaction with uncommitted writes
    let scratch = crate::exec::test_support::write_scratch(&g);
    let write_graph = ExecGraph::write(&g, &scratch);

    // Node 0 updated: age 25 -> 5 (no longer > 20)
    write_graph.set_property_node(ids[0], "age", Value::Int(5));

    // Node 1 deleted in write overlay
    write_graph.delete_node(ids[1], false);

    // Node 6 created in write overlay: age 50 (> 20)
    let mut p6 = BTreeMap::new();
    p6.insert("age".into(), Value::Int(50));
    p6.insert("tag".into(), Value::String(Arc::from("delta")));
    let id6 = write_graph.create_node(vec!["Person".into()], p6).unwrap();
    ids.push(id6);

    let pred = Expr::Binary {
        op: BinaryOp::Gt,
        left: Box::new(var_prop("n", "age")),
        right: Box::new(Expr::Int(20)),
    };
    let code = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        std::iter::empty(),
        std::slice::from_ref(&pred),
    )
    .unwrap();

    let ctx = ExecCtx::new(&write_graph, &params);
    let mut prepared = code.prepare(ctx).unwrap();

    let mut scalar_expected = Vec::with_capacity(ids.len());
    for &id in &ids {
        scalar_expected.push(prepared.admits(ctx, id).unwrap());
    }

    let mut mask = SelectionMask::all_set(ids.len());
    prepared.eval_batch(ctx, &ids, &mut mask).unwrap();

    for (i, &expected) in scalar_expected.iter().enumerate() {
        assert_eq!(
            mask.is_set(i),
            expected,
            "write overlay divergence at index {i}"
        );
    }

    // Explicit assertions on uncommitted effects:
    // id 0 (updated to age 5) should NOT match > 20
    assert!(!mask.is_set(0));
    // id 1 (deleted in overlay) should NOT match
    assert!(!mask.is_set(1));
    // id 6 (created with age 50 in overlay) SHOULD match > 20
    assert!(mask.is_set(ids.len() - 1));
}

/// Two nodes for the short-circuit tests: `bad` (ok = false) holds a map
/// where `x IN v` needs a list, so evaluating that `IN` raises; `good`
/// (ok = true) holds a list containing `x`.
fn guarded_graph() -> (Graph, NodeId, NodeId) {
    let g = Graph::default();
    g.begin_write().unwrap();
    let node = |ok: bool, v: Value| {
        let mut p = BTreeMap::new();
        p.insert("ok".into(), Value::Bool(ok));
        p.insert("x".into(), Value::Int(1));
        p.insert("v".into(), v);
        g.create_node(vec!["P".into()], p).unwrap()
    };
    let bad = node(false, Value::Map(Default::default()));
    let good = node(true, Value::List(vec![Value::Int(1)].into()));
    g.commit_write();
    (g, bad, good)
}

/// `n.x IN n.v`: the right operand that raises on the `bad` node.
fn x_in_v() -> Expr {
    Expr::Binary {
        op: BinaryOp::In,
        left: Box::new(var_prop("n", "x")),
        right: Box::new(var_prop("n", "v")),
    }
}

/// `AND`/`OR` short-circuit in the compiled program: a decided left operand
/// skips the right, so the `IN` over a non-list never runs for the rows its
/// guard decides.
#[test]
fn and_or_jump_past_a_right_operand_the_left_decides() {
    let (g, bad_id, good_id) = guarded_graph();
    let v = var_tok("n");
    let params = BTreeMap::new();
    let graph = ExecGraph::read(&g);
    let ctx = ExecCtx::new(&graph, &params);
    for op in [BinaryOp::And, BinaryOp::Or] {
        // The guard decides on the `bad` node: false AND <error> is false,
        // true OR <error> is true.
        let decisive = op.decisive_value().unwrap();
        let pred = Expr::Binary {
            op,
            left: Box::new(flag_is("n", !decisive)),
            right: Box::new(x_in_v()),
        };
        let code = NodeBytecode::compile_entries_and_exprs(
            Some(&v),
            std::iter::empty(),
            std::slice::from_ref(&pred),
        )
        .unwrap();
        let mut prepared = code.prepare(ctx).unwrap();
        assert_eq!(prepared.admits(ctx, bad_id).unwrap(), decisive);
        // The undecided row still evaluates the right operand: it holds.
        assert!(prepared.admits(ctx, good_id).unwrap());
        check_differential(&g, &[bad_id, good_id], &code, &params);
    }
}

/// A flattened conjunct chain — property-map entries then `WHERE` terms —
/// guards its later conjuncts the way an explicit `AND` does.
#[test]
fn a_conjunct_chain_skips_later_conjuncts_once_one_is_false() {
    let (g, bad_id, good_id) = guarded_graph();
    let v = var_tok("n");
    let params = BTreeMap::new();
    let graph = ExecGraph::read(&g);
    let ctx = ExecCtx::new(&graph, &params);
    let ok = Expr::Bool(true);
    let conjuncts = [x_in_v()];
    let code = NodeBytecode::compile_entries_and_exprs(
        Some(&v),
        [(named_tok("ok"), &ok)],
        conjuncts.iter(),
    )
    .unwrap();
    let mut prepared = code.prepare(ctx).unwrap();
    assert!(!prepared.admits(ctx, bad_id).unwrap());
    assert!(prepared.admits(ctx, good_id).unwrap());
    check_differential(&g, &[bad_id, good_id], &code, &params);
}

fn flag_is(var: &str, want: bool) -> Expr {
    Expr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(var_prop(var, "ok")),
        right: Box::new(Expr::Bool(want)),
    }
}
