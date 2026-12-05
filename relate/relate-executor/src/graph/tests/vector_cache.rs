//! The vector index's catalog-detail and cache-slot lifecycle: the typed
//! detail a `CREATE VECTOR INDEX` stores, the malformed-detail refusals, and
//! the pair's lazily built cache slots retiring with their index.

use super::vector_index_detail;
use super::*;

/// A dropped vector index retires its pair's lazily built cache slots: the
/// packed matrix and the binary companion (ADR-0705, ADR-0424). A surviving
/// slot would keep dirty-marking a pair no index reads, and would hand a
/// re-created index of another dimension a slot the serve gate declines
/// forever.
#[test]
fn drop_index_retires_the_pairs_vector_cache_slots() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let dim4: Value = Value::List(
        [1.0f64, 0.0, 0.0, 0.0]
            .iter()
            .map(|&x| Value::Float(x))
            .collect::<Vec<_>>()
            .into(),
    );
    let id = g
        .create_node(
            vec!["Doc".into()],
            BTreeMap::from([("embedding".to_string(), dim4)]),
        )
        .unwrap();
    g.commit_write();
    let created = g.commit_ts();
    g.apply_redo(
        vec![RedoOp::CatalogIndexDetail {
            name: "vec_idx".into(),
            detail: vector_index_detail(),
            options: redo::props_json(&BTreeMap::new()),
        }],
        created + 1,
    )
    .unwrap();
    // The search snapshot is the store's head: a first build behind it
    // declines (a write could have landed unmarked).
    let ts = g.commit_ts();

    // Both slots materialize on their pair's first search.
    assert!(g
        .with_vector_companion("Doc", "embedding", ts, 4, None, |c| Some(c.rows().count()))
        .unwrap()
        .is_some());
    assert!(g
        .with_vector_matrix("Doc", "embedding", ts, 4, None, |m| m.rows().count())
        .unwrap()
        .is_some());
    let pair = (
        g.label_id("Doc").unwrap(),
        g.prop_key_id("embedding").unwrap(),
    );
    assert!(g.indexes.vector_companions.contains_key(&pair));
    assert!(g.indexes.vector_matrices.contains_key(&pair));

    g.apply_redo(
        vec![RedoOp::DropIndex {
            name: "vec_idx".into(),
        }],
        ts + 1,
    )
    .unwrap();
    assert!(
        !g.indexes.vector_companions.contains_key(&pair),
        "the companion slot drops with the index"
    );
    assert!(
        !g.indexes.vector_matrices.contains_key(&pair),
        "the matrix slot drops with the index"
    );

    // A write after the drop neither re-creates a slot nor grows a dirty map.
    g.begin_write().unwrap();
    g.set_property_node(id, "embedding", Value::Float(0.0));
    g.commit_write();
    assert!(g.indexes.vector_companions.is_empty());
    assert!(g.indexes.vector_matrices.is_empty());
}

#[test]
fn apply_redo_catalog_index_detail_stores_the_typed_model() {
    let g = Graph::default();
    let detail = vector_index_detail();
    let op = RedoOp::CatalogIndexDetail {
        name: "vec_idx".into(),
        detail: detail.clone(),
        options: redo::props_json(&BTreeMap::from([(
            "indexConfig".to_string(),
            Value::Map(
                BTreeMap::from([("vector.dimensions".to_string(), Value::Int(1536))]).into(),
            ),
        )])),
    };
    g.apply_redo(vec![op], 1).unwrap();
    let theater = g.theater.lock().unwrap();
    assert_eq!(theater.index_details.get("vec_idx"), Some(&detail));
    assert_eq!(
        theater.index_options["vec_idx"]["indexConfig"],
        Value::Map(BTreeMap::from([("vector.dimensions".to_string(), Value::Int(1536))]).into())
    );
}

#[test]
fn apply_redo_malformed_index_detail_options_returns_err() {
    let g = Graph::default();
    let op = RedoOp::CatalogIndexDetail {
        name: "idx".into(),
        detail: crate::redo::IndexDetailSpec {
            kind: crate::redo::IndexKindSpec::Range,
            relationship: false,
            labels: vec!["L".into()],
            properties: vec!["p".into()],
            with_properties: vec![],
        },
        options: serde_json::json!("corrupted"),
    };
    assert!(g.apply_redo(vec![op], 1).is_err());
    // Nothing was silently stored: the decode failure aborts the op.
    let theater = g.theater.lock().unwrap();
    assert!(theater.index_details.is_empty());
    assert!(theater.index_options.is_empty());
}

#[test]
fn apply_redo_malformed_index_detail_option_value_returns_err() {
    let g = Graph::default();
    let op = RedoOp::CatalogIndexDetail {
        name: "idx".into(),
        detail: vector_index_detail(),
        options: serde_json::json!({"indexConfig": {"not": "tagged"}}),
    };
    assert!(g.apply_redo(vec![op], 1).is_err());
    assert!(g.theater.lock().unwrap().index_details.is_empty());
}
