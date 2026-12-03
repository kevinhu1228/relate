use relate_ir::{Clause, Expr, MapProjectionItem, PatternElement, RemoveItem, SetItem};

use crate::const_with::MAX_CONST_EXPR_NODES;
use crate::{plan_of, plan_output_names_expect, plan_parameter_names, MatchStrategy};

#[test]
fn pokec_q35_verbatim_elides_with_and_selects_wcoj_intersect() {
    let plan = plan_of(
        r#"WITH "kosicky kraj, roznava" AS r
           MATCH (a:User {region: r})-[:KNOWS]->(b:User {region: r})-[:KNOWS]->(c:User {region: r})-[:KNOWS]->(a)
           RETURN count(*) AS closed_walks"#,
    );
    let [clauses] = plan.parts.as_slice() else {
        panic!("expected one part");
    };
    assert_eq!(clauses.len(), 2, "leading WITH should be elided");
    assert!(matches!(clauses[0], Clause::Match { .. }));
    assert!(matches!(clauses[1], Clause::Return { .. }));

    // Verify all three node property maps in both `nodes` and `elements`
    // hold the concrete string literal `"kosicky kraj, roznava"`.
    if let Clause::Match { patterns, .. } = &clauses[0] {
        let pat = &patterns[0];
        let expected_props = Some(Expr::Map(vec![(
            "region".to_string(),
            Expr::String("kosicky kraj, roznava".to_string()),
        )]));
        for node in &pat.nodes[..3] {
            assert_eq!(node.properties, expected_props);
        }
        let mut elem_nodes = 0;
        for elem in &pat.elements {
            if let PatternElement::Node(node) = elem {
                if elem_nodes < 3 {
                    assert_eq!(node.properties, expected_props);
                }
                elem_nodes += 1;
            }
        }
        assert_eq!(elem_nodes, 4);
    }

    assert_eq!(
        plan.match_strategy(0, 0),
        Some(MatchStrategy::WcojIntersect)
    );
}

#[test]
fn pokec_q35_tuned_elides_with_and_selects_morsel_pipeline() {
    let plan = plan_of(
        r#"WITH "kosicky kraj, roznava" AS r
           MATCH (a:User {region: r})-[:KNOWS]->(b:User {region: r})-[:KNOWS]->(c:User {region: r})
           WHERE EXISTS { (c)-[:KNOWS]->(a) }
           RETURN count(*) AS closed_walks"#,
    );
    let [clauses] = plan.parts.as_slice() else {
        panic!("expected one part");
    };
    assert_eq!(clauses.len(), 2, "leading WITH should be elided");
    assert!(matches!(clauses[0], Clause::Match { .. }));
    assert_eq!(
        plan.match_strategy(0, 0),
        Some(MatchStrategy::MorselPipeline)
    );
}

#[test]
fn leading_list_literal_is_propagated_and_elided() {
    let plan = plan_of("WITH [1, 2, 3] AS ids MATCH (n:User) WHERE n.id IN ids RETURN n.id");
    let [clauses] = plan.parts.as_slice() else {
        panic!("expected one part");
    };
    assert_eq!(clauses.len(), 2);
    let Clause::Match { where_clause, .. } = &clauses[0] else {
        panic!("expected MATCH at index 0");
    };
    let Some(Expr::Binary { right, .. }) = where_clause else {
        panic!("expected IN predicate in WHERE, got {where_clause:?}");
    };
    assert_eq!(
        right.as_ref(),
        &Expr::List(vec![Expr::Int(1), Expr::Int(2), Expr::Int(3)])
    );
}

#[test]
fn leading_parameter_is_propagated_when_used_and_preserved_when_unused() {
    let used = plan_of("WITH $param AS r MATCH (n:User {region: r}) RETURN count(*) AS c");
    assert_eq!(used.parts[0].len(), 2, "used $param WITH should be elided");
    assert_eq!(plan_parameter_names(&used), vec!["param"]);
    if let Clause::Match { patterns, .. } = &used.parts[0][0] {
        assert_eq!(
            patterns[0].nodes[0].properties,
            Some(Expr::Map(vec![(
                "region".to_string(),
                Expr::Parameter("param".to_string())
            )]))
        );
    } else {
        panic!("expected MATCH at index 0");
    }

    let unused = plan_of("WITH $unused AS r MATCH (n:User) RETURN count(*) AS c");
    assert_eq!(
        unused.parts[0].len(),
        3,
        "unused $param WITH must not be elided"
    );
    assert_eq!(plan_parameter_names(&unused), vec!["unused"]);
}

fn assert_leading_with_kept(cases: &[&str]) {
    for cypher in cases {
        let plan = plan_of(cypher);
        assert!(
            matches!(plan.parts[0][0], Clause::With { .. }),
            "expected leading WITH preserved for: {cypher}"
        );
    }
}

#[test]
fn declines_return_star_and_with_star() {
    assert_leading_with_kept(&[
        r#"WITH "x" AS r MATCH (a) RETURN *"#,
        r#"WITH "x" AS r MATCH (a) WITH * RETURN a"#,
    ]);
}

#[test]
fn declines_unaliased_return_referencing_bound_var_and_preserves_column_names() {
    let bare = plan_of(r#"WITH "x" AS r MATCH (a) RETURN r"#);
    assert!(matches!(bare.parts[0][0], Clause::With { .. }));
    assert_eq!(plan_output_names_expect(&bare), vec!["r"]);

    let compound = plan_of(r#"WITH "x" AS r MATCH (a) RETURN r + "!""#);
    assert!(matches!(compound.parts[0][0], Clause::With { .. }));
    assert_eq!(plan_output_names_expect(&compound), vec![r#"r + "!""#]);
}

#[test]
fn declines_impure_functions_and_with_modifiers() {
    assert_leading_with_kept(&[
        "WITH rand() AS r MATCH (a) RETURN count(*) AS c",
        "WITH timestamp() AS t MATCH (a) RETURN count(*) AS c",
        "WITH 1 AS x WHERE x > 0 MATCH (a) RETURN count(*) AS c",
        "WITH DISTINCT 1 AS x MATCH (a) RETURN count(*) AS c",
        "WITH 1 AS x LIMIT 0 MATCH (a) RETURN count(*) AS c",
        "WITH 1 AS x SKIP 0 MATCH (a) RETURN count(*) AS c",
        "WITH 1 AS x ORDER BY x MATCH (a) RETURN count(*) AS c",
    ]);
}

#[test]
fn declines_call_subqueries() {
    assert_leading_with_kept(&[
        "WITH 1 AS x CALL { WITH x RETURN x AS y } RETURN y",
        "WITH 1 AS x CALL (x) { RETURN x AS y } RETURN y",
    ]);
}

#[test]
fn respects_lexical_shadowing_in_list_comprehension() {
    let plan = plan_of("WITH 99 AS x MATCH (a) RETURN [x IN [1, 2] | x] AS xs, x AS outer");
    assert_eq!(plan.parts[0].len(), 2, "leading WITH should be elided");
    let Clause::Return { items, .. } = &plan.parts[0][1] else {
        panic!("expected RETURN at index 1");
    };
    let Expr::ListComp {
        ident, projection, ..
    } = &items[0].expr
    else {
        panic!("expected ListComp in first RETURN item");
    };
    assert_eq!(
        projection.as_ref(),
        &Expr::Variable(ident.clone()),
        "inner shadowed `x` must not be substituted"
    );
    assert_eq!(
        items[1].expr,
        Expr::Int(99),
        "outer `x` should be substituted"
    );
}

#[test]
fn stops_substituting_after_subsequent_with_shadows_variable() {
    let plan = plan_of(
        "WITH 1 AS r MATCH (a {v: r}) WITH a.other AS r MATCH (b {v: r}) RETURN count(*) AS c",
    );
    assert_eq!(
        plan.parts[0].len(),
        4,
        "leading WITH elided, 4 clauses remain"
    );
    let Clause::Match {
        patterns: first_pats,
        ..
    } = &plan.parts[0][0]
    else {
        panic!("expected first MATCH at index 0");
    };
    assert_eq!(
        first_pats[0].nodes[0].properties,
        Some(Expr::Map(vec![("v".to_string(), Expr::Int(1))])),
        "first MATCH should receive substituted literal 1"
    );
    let Clause::Match {
        patterns: second_pats,
        ..
    } = &plan.parts[0][2]
    else {
        panic!("expected second MATCH at index 2");
    };
    assert!(
        matches!(
            &second_pats[0].nodes[0].properties,
            Some(Expr::Map(entries))
                if entries.len() == 1
                    && entries[0].0 == "v"
                    && matches!(&entries[0].1, Expr::Variable(var) if var == "r")
        ),
        "second MATCH after shadowing WITH must still read variable `r`, got {:?}",
        second_pats[0].nodes[0].properties
    );
}

#[test]
fn next_stage_leading_with_is_not_elided() {
    let plan = plan_of("RETURN 1 AS a NEXT WITH 2 AS b MATCH (n) RETURN b AS out");
    let next = plan.next.as_deref().expect("expected NEXT stage");
    assert!(
        matches!(next.parts[0][0], Clause::With { .. }),
        "NEXT stage leading WITH must never be elided"
    );
}

#[test]
fn set_and_remove_compound_targets_substitute_active_index() {
    use relate_ir::{LabelExpr, Projection, WithOrigin};
    use relate_names::SmallName;

    // Parsed Cypher compound targets: `SET ([n][i]).v = 1` and `REMOVE ([n][i]).v`.
    let set_prop = plan_of("WITH 0 AS i MATCH (n) SET ([n][i]).v = 1 RETURN count(*) AS c");
    assert_eq!(set_prop.parts[0].len(), 3, "leading WITH should be elided");
    let Clause::Set { items } = &set_prop.parts[0][1] else {
        panic!("expected SET at index 1");
    };
    let SetItem::Property { target, .. } = &items[0] else {
        panic!("expected SetItem::Property, got {:?}", items[0]);
    };
    assert!(
        matches!(
            target,
            Expr::Property { expr, .. }
                if matches!(expr.as_ref(), Expr::Subscript { index, .. } if index.as_ref() == &Expr::Int(0))
        ),
        "expected substituted index 0 in SET property target, got {target:?}"
    );

    let remove_prop = plan_of("WITH 0 AS i MATCH (n) REMOVE ([n][i]).v RETURN count(*) AS c");
    assert_eq!(
        remove_prop.parts[0].len(),
        3,
        "leading WITH should be elided"
    );
    let Clause::Remove { items } = &remove_prop.parts[0][1] else {
        panic!("expected REMOVE at index 1");
    };
    let RemoveItem::Property { target } = &items[0] else {
        panic!("expected RemoveItem::Property, got {:?}", items[0]);
    };
    assert!(
        matches!(
            target,
            Expr::Property { expr, .. }
                if matches!(expr.as_ref(), Expr::Subscript { index, .. } if index.as_ref() == &Expr::Int(0))
        ),
        "expected substituted index 0 in REMOVE property target, got {target:?}"
    );

    // Direct IR check for `SetItem::Labels` / `RemoveItem::Labels` with a
    // compound `nodes[i]` target: must substitute `i` -> `0`, never leaving `i` dangling.
    let leading = Clause::With {
        distinct: false,
        group_by: None,
        items: vec![Projection {
            expr: Expr::Int(0),
            alias: Some(SmallName::from_name("i")),
            source_text: None,
        }],
        order: Vec::new(),
        skip: None,
        limit: None,
        where_clause: None,
        origin: WithOrigin::Explicit,
    };
    let compound_target = Expr::Subscript {
        expr: Box::new(Expr::Variable(SmallName::from_name("nodes"))),
        index: Box::new(Expr::Variable(SmallName::from_name("i"))),
    };
    let mut clauses = vec![
        leading,
        Clause::Set {
            items: vec![SetItem::Labels {
                target: compound_target.clone(),
                labels: vec![LabelExpr::Label(SmallName::from_name("L"))],
            }],
        },
        Clause::Remove {
            items: vec![RemoveItem::Labels {
                target: compound_target,
                labels: vec![LabelExpr::Label(SmallName::from_name("L"))],
            }],
        },
    ];
    crate::const_with::propagate_and_elide_leading_const_with(&mut clauses);
    assert_eq!(clauses.len(), 2, "leading WITH should be elided");
    let Clause::Set { items: set_items } = &clauses[0] else {
        panic!("expected SET at index 0");
    };
    let SetItem::Labels { target, .. } = &set_items[0] else {
        panic!("expected SetItem::Labels");
    };
    assert!(
        matches!(target, Expr::Subscript { index, .. } if index.as_ref() == &Expr::Int(0)),
        "expected substituted index 0 in SetItem::Labels target, got {target:?}"
    );
    let Clause::Remove {
        items: remove_items,
    } = &clauses[1]
    else {
        panic!("expected REMOVE at index 1");
    };
    let RemoveItem::Labels { target, .. } = &remove_items[0] else {
        panic!("expected RemoveItem::Labels");
    };
    assert!(
        matches!(target, Expr::Subscript { index, .. } if index.as_ref() == &Expr::Int(0)),
        "expected substituted index 0 in RemoveItem::Labels target, got {target:?}"
    );
}

#[test]
fn signed_numeric_literals_are_propagated_and_elided() {
    for cypher in [
        "WITH -1 AS x MATCH (n {v: x}) RETURN count(*) AS c",
        "WITH +2.5 AS x MATCH (n {v: x}) RETURN count(*) AS c",
    ] {
        let plan = plan_of(cypher);
        assert_eq!(
            plan.parts[0].len(),
            2,
            "signed numeric literal WITH should be elided for: {cypher}"
        );
        assert!(matches!(plan.parts[0][0], Clause::Match { .. }));
    }
}

#[test]
fn map_projection_shorthand_rewrites_when_aliased_and_declines_when_unaliased() {
    let aliased = plan_of(r#"WITH "x" AS r MATCH (a) RETURN a { r } AS m"#);
    assert_eq!(aliased.parts[0].len(), 2, "aliased map projection elides");
    let Clause::Return { items, .. } = &aliased.parts[0][1] else {
        panic!("expected RETURN at index 1");
    };
    let Expr::MapProjection {
        items: proj_items, ..
    } = &items[0].expr
    else {
        panic!("expected MapProjection, got {:?}", items[0].expr);
    };
    assert!(
        matches!(
            &proj_items[0],
            MapProjectionItem::KeyValue { key, value }
                if key == "r" && value == &Expr::String("x".to_string())
        ),
        "shorthand `r` must rewrite to KeyValue, got {:?}",
        proj_items[0]
    );

    let unaliased = plan_of(r#"WITH "x" AS r MATCH (a) RETURN a { r }"#);
    assert!(
        matches!(unaliased.parts[0][0], Clause::With { .. }),
        "unaliased RETURN referencing active `r` inside map projection must decline"
    );
}

#[test]
fn return_alias_shadows_leading_with_binding_in_order_by() {
    let plan = plan_of(r#"WITH "x" AS r MATCH (a {region: r}) RETURN a.x AS r ORDER BY r"#);
    assert_eq!(plan.parts[0].len(), 2, "leading WITH should be elided");
    let Clause::Return { order, .. } = &plan.parts[0][1] else {
        panic!("expected RETURN at index 1");
    };
    assert!(
        matches!(&order[0].expr, Expr::Variable(var) if var == "r"),
        "ORDER BY r must keep projected alias `r`, got {:?}",
        order[0].expr
    );
}

#[test]
fn union_elides_leading_const_with_on_eligible_arm_only() {
    let plan = plan_of(
        r#"WITH "x" AS r MATCH (a:User {region: r}) RETURN a.id AS id
           UNION ALL
           MATCH (b:User) RETURN b.id AS id"#,
    );
    assert_eq!(plan.parts.len(), 2);
    assert_eq!(
        plan.parts[0].len(),
        2,
        "first UNION arm elides leading WITH"
    );
    assert!(matches!(plan.parts[0][0], Clause::Match { .. }));
    assert_eq!(plan.parts[1].len(), 2, "second UNION arm stays intact");
    assert!(matches!(plan.parts[1][0], Clause::Match { .. }));
}

#[test]
fn oversized_list_literal_declines_cleanly() {
    let elems = (0..=MAX_CONST_EXPR_NODES)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let cypher =
        format!("WITH [{elems}] AS big MATCH (n:User) WHERE n.id IN big RETURN count(*) AS c");
    let plan = plan_of(&cypher);
    assert!(
        matches!(plan.parts[0][0], Clause::With { .. }),
        "oversized constant list exceeding MAX_CONST_EXPR_NODES must decline"
    );
}
