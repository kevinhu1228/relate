use super::fixtures::graph_with_typed_and_user_maps;
use super::*;

fn assert_json_snapshot_roundtrip(store: &StoreTarget, reopened: &StoreTarget) {
    let graph = graph_with_typed_and_user_maps();
    crate::checkpoint(store, &graph, None).unwrap();
    let raw = crate::snapshot::get_object(store, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(data["value_encoding"], 4);
    assert_eq!(data["nodes"][0]["properties"]["point"]["__type"], "point");
    assert_eq!(data["nodes"][0]["properties"]["vector"]["__type"], "vector");
    assert_eq!(data["nodes"][0]["properties"]["vector"]["coord"], "FLOAT32");
    // The packed buffer (ADR-0735): family tag, dimension, base64 of the
    // little-endian bytes — not a JSON number per coordinate.
    let vector = &data["nodes"][0]["properties"]["vector"];
    assert_eq!(vector["fam"], "f32");
    assert_eq!(vector["dim"], 2);
    assert!(vector.get("values").is_none());
    // Two f32 coordinates are 8 bytes: 12 base64 characters.
    assert_eq!(vector["b"].as_str().unwrap().len(), 12);
    assert_eq!(
        data["nodes"][1]["properties"]["payload"][0]["__type"],
        "map"
    );
    assert_eq!(
        data["nodes"][1]["properties"]["payload"][0]["value"]["__type"],
        "point"
    );
    assert_eq!(
        data["relationships"][0]["properties"]["payload"]["__type"],
        "map"
    );
    assert_eq!(
        data["relationships"][0]["properties"]["payload"]["value"]["duration"]["__type"],
        "duration"
    );

    let (loaded, _wal) = crate::open_store::<relate_executor::Graph>(reopened).unwrap();
    for id in [1, 2] {
        assert_eq!(
            loaded.node(id).unwrap().properties,
            graph.node(id).unwrap().properties
        );
    }
    assert_eq!(
        loaded.rel(3).unwrap().properties,
        graph.rel(3).unwrap().properties
    );
}

#[test]
fn json_snapshot_roundtrip_native_vfs() {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap();
    let store = crate::parse_uri_with_options(uri, None, Some(SnapshotCodecKind::Json)).unwrap();
    let reopened = store.clone();
    assert_json_snapshot_roundtrip(&store, &reopened);
}

#[test]
fn json_snapshot_roundtrip_memory_vfs() {
    let store = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    assert_json_snapshot_roundtrip(&store, &store.clone());
}

fn snapshot(property: serde_json::Value, encoding: Option<u64>) -> GraphData {
    let mut json = serde_json::json!({
        "nodes": [{"id": 1, "labels": ["N"], "properties": {"p": property}}],
        "relationships": [], "next_node_id": 2, "next_rel_id": 1
    });
    if let Some(version) = encoding {
        json["value_encoding"] = version.into();
    }
    serde_json::from_value(json).unwrap()
}

#[test]
fn snapshot_header_selects_legacy_or_escaped_map_decoding() {
    let bytes = serde_json::json!({"__type":"map","value":{"x":1}});
    let legacy = graph_from_data::<relate_executor::Graph>(snapshot(bytes.clone(), None), 1, None)
        .unwrap()
        .0;
    let node = legacy.node_at(1, 1).unwrap();
    let Value::Map(map) = &node.properties["p"] else {
        panic!("expected map")
    };
    assert_eq!(map["__type"], Value::String("map".into()));
    assert_eq!(
        map["value"],
        Value::map(std::collections::BTreeMap::from([(
            "x".into(),
            Value::Int(1)
        )]))
    );

    let v2 = graph_from_data::<relate_executor::Graph>(snapshot(bytes, Some(2)), 2, None)
        .unwrap()
        .0;
    let node = v2.node_at(1, 1).unwrap();
    let Value::Map(map) = &node.properties["p"] else {
        panic!("expected map")
    };
    assert_eq!(map.len(), 1);
    assert_eq!(map["x"], Value::Int(1));
    let empty = Graph::default();
    let (data, marker) = graph_to_data(&empty, 0, empty.checkpoint_theater(), None).unwrap();
    assert_eq!(
        marker,
        crate::version::PublishedMarker::ValueEncoding(
            crate::version::value_encoding::CURRENT_VERSION
        )
    );
    assert_eq!(
        data.value_encoding,
        Some(crate::version::value_encoding::CURRENT_VERSION)
    );
}

#[test]
fn snapshot_rejects_malformed_nested_tags_and_unknown_versions() {
    let bad = serde_json::json!({"nested":[{"__type":"point","srid":7203,"x":1}]});
    let err = graph_from_data::<relate_executor::Graph>(snapshot(bad.clone(), None), 1, None)
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains("node 1: invalid graph property $.p.nested[0].y"),
        "{err}"
    );
    assert!(graph_from_data::<relate_executor::Graph>(snapshot(bad, Some(2)), 2, None).is_err());
    // The registry classification is the one value_encoding gate; the
    // first marker past the declared vocabulary is unreadable and the
    // load fails naming it (derived, never hand-written).
    let unreadable = crate::version::value_encoding::UUID_VERSION + 1;
    assert_eq!(
        crate::version::value_encoding::classify(unreadable, false),
        crate::version::Classification::Unreadable(unreadable)
    );
    let store = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    crate::snapshot::put_object(
        &store,
        GRAPH_JSON,
        format!(
            "{{\"value_encoding\":{unreadable},\"nodes\":[],\"relationships\":[],\"next_node_id\":0,\"next_rel_id\":0}}"
        )
        .as_bytes(),
    )
    .unwrap();
    let err = load_with_checkpoint_lsn::<relate_executor::Graph>(&store)
        .err()
        .unwrap()
        .to_string();
    assert!(
        err.contains(&format!("unsupported graph value encoding: {unreadable}")),
        "{err}"
    );
    let mut invalid_header =
        serde_json::json!({"nodes":[],"relationships":[],"next_node_id":1,"next_rel_id":1});
    invalid_header["value_encoding"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<GraphData>(invalid_header).is_err());
}

const ONTOLOGY_DOC: &str = r#"{"version":1,"classes":[{"name":"Person"}]}"#;

#[test]
fn ontology_document_roundtrips_inline_at_value_encoding_5() {
    let store = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    let graph = graph_with_typed_and_user_maps();
    crate::checkpoint(&store, &graph, Some(ONTOLOGY_DOC)).unwrap();

    let raw = crate::snapshot::get_object(&store, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    // The format follows the content (ADR-0120 §8): the inline ontology
    // writes encoding 5.
    assert_eq!(data["value_encoding"], 5);
    assert_eq!(data["ontology"], ONTOLOGY_DOC);
    // The manifest.json envelope is unchanged (ADR-0120 §6).
    let envelope: serde_json::Value =
        serde_json::from_slice(&crate::snapshot::get_object(&store, "manifest.json").unwrap())
            .unwrap();
    assert!(envelope.get("ontology").is_none());
    assert_eq!(envelope["codec"], "json");

    let LoadedSnapshot::<relate_executor::Graph> {
        graph: loaded,
        ontology,
        marker,
        ..
    } = load_with_checkpoint_lsn::<relate_executor::Graph>(&store).unwrap();
    assert_eq!(ontology.as_deref(), Some(ONTOLOGY_DOC));
    assert_eq!(marker, crate::version::SnapshotMarker::Current);
    assert_eq!(loaded.live_node_count(), graph.live_node_count());

    // Without an ontology the same graph stays at encoding 4 with no field.
    let bare = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    crate::checkpoint(&bare, &graph, None).unwrap();
    let raw = crate::snapshot::get_object(&bare, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(data["value_encoding"], 4);
    assert!(data.get("ontology").is_none());
    let LoadedSnapshot::<relate_executor::Graph> {
        ontology, marker, ..
    } = load_with_checkpoint_lsn::<relate_executor::Graph>(&bare).unwrap();
    assert_eq!(ontology, None);
    assert_eq!(marker, crate::version::SnapshotMarker::Current);
}

#[test]
fn uuid_property_roundtrips_at_value_encoding_6() {
    // ADR-0747: a UUID property persists under its `uuid` tag, and the
    // checkpoint stamps marker 4 — format follows content, outranking the
    // ontology dimension.
    const UUID: u128 = 0x550e8400_e29b_41d4_a716_446655440000;
    let graph = super::fixtures::graph_with(
        std::collections::BTreeMap::from([
            ("u".into(), Value::Uuid(UUID)),
            ("nested".into(), Value::List(vec![Value::Uuid(UUID)].into())),
        ]),
        Default::default(),
        Default::default(),
    );
    let store = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    crate::checkpoint(&store, &graph, None).unwrap();
    let raw = crate::snapshot::get_object(&store, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        data["value_encoding"],
        serde_json::Value::from(crate::version::value_encoding::UUID_VERSION)
    );
    assert_eq!(
        data["nodes"][0]["properties"]["u"],
        serde_json::json!({"__type": "uuid", "value": "550e8400-e29b-41d4-a716-446655440000"})
    );
    assert_eq!(
        data["nodes"][0]["properties"]["nested"][0],
        serde_json::json!({"__type": "uuid", "value": "550e8400-e29b-41d4-a716-446655440000"})
    );

    let LoadedSnapshot::<relate_executor::Graph> {
        graph: loaded,
        marker,
        ..
    } = load_with_checkpoint_lsn::<relate_executor::Graph>(&store).unwrap();
    assert_eq!(marker, crate::version::SnapshotMarker::Current);
    assert_eq!(loaded.node(1).unwrap().properties["u"], Value::Uuid(UUID));
    assert_eq!(
        loaded.node(1).unwrap().properties["nested"],
        Value::List(vec![Value::Uuid(UUID)].into())
    );

    // The uuid dimension outranks ontology: a uuid-bearing checkpoint
    // with an ontology still stamps the uuid marker, and both facts
    // reload.
    let both = crate::memory_store_with_codec(SnapshotCodecKind::Json).unwrap();
    crate::checkpoint(&both, &graph, Some(ONTOLOGY_DOC)).unwrap();
    let raw = crate::snapshot::get_object(&both, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        data["value_encoding"],
        serde_json::Value::from(crate::version::value_encoding::UUID_VERSION)
    );
    assert_eq!(data["ontology"], ONTOLOGY_DOC);
    let LoadedSnapshot::<relate_executor::Graph> {
        graph: loaded,
        ontology,
        marker,
        ..
    } = load_with_checkpoint_lsn::<relate_executor::Graph>(&both).unwrap();
    assert_eq!(ontology.as_deref(), Some(ONTOLOGY_DOC));
    assert_eq!(marker, crate::version::SnapshotMarker::Current);
    assert_eq!(loaded.node(1).unwrap().properties["u"], Value::Uuid(UUID));
}

/// Content-mismatched markers (ADR-0120 §8) are readable; migrate-on-open
/// on a durable store normalizes the marker to the content's version
/// without losing the document. The crafted stores edit the durable form
/// the way a writer that maintains the ADR-0481 mirror would — content
/// and `.relate/schema/` mirror moving together — because the
/// open-time drift guard (ADR-0481 §4) refuses a durable form whose
/// schema content and mirror disagree, before any migration runs.
#[test]
fn content_mismatched_value_encoding_migrates_to_the_contents_version() {
    let rewrite = |target: &StoreTarget, edit: &mut dyn FnMut(&mut serde_json::Value)| {
        let mut value: serde_json::Value =
            serde_json::from_slice(&crate::snapshot::get_object(target, GRAPH_JSON).unwrap())
                .unwrap();
        edit(&mut value);
        crate::snapshot::put_object(target, GRAPH_JSON, &serde_json::to_vec(&value).unwrap())
            .unwrap();
    };
    let dir = tempfile::tempdir().unwrap();

    // Encoding 4 with an ontology document migrates to 5.
    let uri = dir.path().join("two-with-ontology");
    let target =
        crate::parse_uri_with_options(uri.to_str().unwrap(), None, Some(SnapshotCodecKind::Json))
            .unwrap();
    crate::checkpoint(&target, &Graph::default(), None).unwrap();
    rewrite(&target, &mut |v| {
        v["ontology"] = serde_json::Value::from(ONTOLOGY_DOC);
    });
    // A durable-form edit without its mirror is drift the guard refuses
    // (ADR-0481 §4), naming the mirror file the content outgrew — the
    // refusal fires before the migration could normalize anything.
    let Err(refused) = crate::open_store_with_report::<relate_executor::Graph>(
        &target,
        relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
    ) else {
        panic!("an ontology the mirror does not carry opened the store")
    };
    assert!(refused.to_string().contains("ontology.json"), "{refused}");
    // The mirror-maintaining writer's shape: the document's mirror file
    // lands beside the content that carries it.
    crate::snapshot::put_object(
        &target,
        crate::schema_files::ONTOLOGY_JSON_FILE,
        ONTOLOGY_DOC.as_bytes(),
    )
    .unwrap();
    let crate::OpenedStore { report, .. } =
        crate::open_store_with_report::<relate_executor::Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
    assert_eq!(
        report.migrations.migration(),
        Some((
            crate::version::Subsystem::ValueEncoding,
            4,
            crate::version::value_encoding::ONTOLOGY_VERSION
        ))
    );
    let ontology = load_with_checkpoint_lsn::<relate_executor::Graph>(&target)
        .unwrap()
        .ontology;
    assert_eq!(ontology.as_deref(), Some(ONTOLOGY_DOC));
    let raw = crate::snapshot::get_object(&target, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(data["value_encoding"], 5);
    assert_eq!(data["ontology"], ONTOLOGY_DOC);

    // Encoding 5 without the document migrates to 4.
    let uri = dir.path().join("three-without-ontology");
    let target =
        crate::parse_uri_with_options(uri.to_str().unwrap(), None, Some(SnapshotCodecKind::Json))
            .unwrap();
    crate::checkpoint(&target, &Graph::default(), Some(ONTOLOGY_DOC)).unwrap();
    rewrite(&target, &mut |v| {
        v.as_object_mut().unwrap().remove("ontology");
    });
    // The mirror moves with the content (ADR-0481 §4): the document's
    // mirror file goes with the field that carried it.
    target
        .vfs()
        .remove_file(crate::schema_files::ONTOLOGY_JSON_FILE)
        .unwrap();
    let crate::OpenedStore { report, .. } =
        crate::open_store_with_report::<relate_executor::Graph>(
            &target,
            relate_core::Error::WAL_PAYLOAD_CAP_BYTES,
        )
        .unwrap();
    assert_eq!(
        report.migrations.migration(),
        Some((
            crate::version::Subsystem::ValueEncoding,
            5,
            crate::version::value_encoding::CURRENT_VERSION
        ))
    );
    let ontology = load_with_checkpoint_lsn::<relate_executor::Graph>(&target)
        .unwrap()
        .ontology;
    assert_eq!(ontology, None);
    let raw = crate::snapshot::get_object(&target, GRAPH_JSON).unwrap();
    let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(data["value_encoding"], 4);
    assert!(data.get("ontology").is_none());
}
