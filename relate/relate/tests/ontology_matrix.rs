//! Feature-level Done-when matrix (Linear LABS-132): the `db.ontology.*`
//! procedures end to end — every write and read goes through Cypher, never
//! the facade — across close/reopen on the three store kinds (Native
//! directory, shared `MemoryVfs`, `.rl` bundle) under both snapshot codecs
//! (Parquet, JSON), plus the WAL/manifest format transitions of ADR-0120
//! §4/§8 driven through the procedure path.
//!
//! `ontology_store.rs` pins the same storage guarantees through the facade
//! (`commit_ontology_set`/`commit_ontology_drop`); `ontology_procedures.rs`
//! pins the procedure semantics (validation, formats, namespaces — the
//! transaction rules in `ontology_transaction_rules.rs`) on a single
//! in-memory store. This file deliberately pins
//! only what neither covers: procedure-driven durability across the full
//! store-kind × codec matrix, and procedure-driven format transitions.

mod common;

use std::sync::Arc;

use relate::{Database, Value};
use relate_storage::{MemoryVfs, SnapshotCodecKind, Vfs};

use common::ce_errors::NOT_QUERYABLE_SUFFIX;
use common::checkpoint::{assert_checkpoint_format, ExpectedOntology};
use common::err_text;
use common::ontology::{canonical, get_doc, set_doc};
use common::store::{magics, opts, segment_magics};

/// The YAML matrix document (the twin-ontology shape, freely formatted —
/// the canonical-form legs pin the storage codec's determinism across
/// reopens: whatever `get` served after the `set` is byte-identical after
/// every reopen, because the store keeps the codec's canonical form).
const DOC_YAML: &str = "\
# matrix document, freely formatted
schema: https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json
id: twin
version: \"1\"
name: Twin
nodes:
  Person:
    label: Person
    properties:
      id:
        type: STRING
        key: true
relationships:
  KNOWS:
    type: KNOWS
    from:
      node: Person
    to:
      node: Person
";

/// The Relate-authored main-shape example (pretty-printed JSON) — the
/// JSON-in leg pins that the store keeps the codec's canonical form of
/// it (compact, the shorthand expanded), served byte-identically after a
/// reopen.
const EXAMPLE_JSON: &str = include_str!("../../relate-ontology/schema/example.json");

const GET_YAML: &str = "CALL db.ontology.get() YIELD ontology RETURN ontology";
const GET_JSON: &str = "CALL db.ontology.get('json') YIELD ontology RETURN ontology";

/// Checkpoint, then drop the handle: an honest close on every store kind.
/// On a shared `MemoryVfs` the explicit checkpoint is what carries the
/// store into the next open (a graceful drop discards the non-durable WAL
/// tail, ADR-0105); on Native and bundle stores it keeps the segment
/// assertions below deterministic.
fn close(db: Database) {
    db.checkpoint().unwrap();
    drop(db);
}

/// ADR-0229 §1/§3: after a reopen the `system_ontologies` namespace stays
/// not queryable — no graph is derived from the stored document — while
/// the procedures against `neo4j` still reach it.
fn assert_namespace_stays_not_queryable(conn: &mut relate::Connection) {
    for query in [
        "USE system_ontologies MATCH (n) RETURN count(n) AS c",
        "USE system_ontologies MATCH ()-[r]->() RETURN count(r) AS c",
    ] {
        let err = err_text(conn.query(query));
        assert!(err.ends_with(NOT_QUERYABLE_SUFFIX), "{query}: {err}");
    }
    let Value::String(document) = get_doc(conn, GET_YAML) else {
        panic!("the procedures still reach the stored document")
    };
    assert!(
        document.contains("id: twin"),
        "the procedures still reach the stored document: {document}"
    );
}

/// One full matrix cell, driven entirely through the procedures:
///
/// 1. YAML `set` → close → reopen: `get()` serves the same bytes it
///    served right after the `set` — the canonical rendering, stable
///    across reopens.
/// 2. `apply` on the reopened store → close → reopen: `get()` still
///    serves the same bytes, the applied graph type survives, and the
///    `system_ontologies` namespace stays not queryable (ADR-0229).
/// 3. `drop` → close → reopen: `get()` returns null.
/// 4. JSON `set` (the vendored example) → close → reopen: `get('json')`
///    serves the codec's canonical form of the pretty-printed original,
///    and the default `get()` renders it as YAML.
fn matrix_cell(reopen: &dyn Fn() -> Database) {
    let db = reopen();
    let mut conn = db.connect().unwrap();
    assert_eq!(get_doc(&mut conn, GET_YAML), Value::Null);
    set_doc(&mut conn, DOC_YAML).unwrap();
    let stored_yaml = get_doc(&mut conn, GET_YAML);
    let Value::String(stored_yaml) = &stored_yaml else {
        panic!("expected the canonical YAML rendering, got {stored_yaml:?}")
    };
    assert!(stored_yaml.contains("id_Person_key"), "{stored_yaml}");
    drop(conn);
    close(db);

    let db = reopen();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        get_doc(&mut conn, GET_YAML),
        Value::String(stored_yaml.clone()),
        "the canonical rendering is byte-identical after a close/reopen"
    );
    conn.query("CALL db.ontology.apply()").unwrap();
    drop(conn);
    close(db);

    let db = reopen();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        get_doc(&mut conn, GET_YAML),
        Value::String(stored_yaml.clone()),
        "the canonical rendering survives apply + close/reopen unchanged"
    );
    assert_namespace_stays_not_queryable(&mut conn);
    conn.query("CALL db.ontology.drop()").unwrap();
    drop(conn);
    close(db);

    let db = reopen();
    let mut conn = db.connect().unwrap();
    assert_eq!(
        get_doc(&mut conn, GET_YAML),
        Value::Null,
        "drop survives a close/reopen"
    );
    set_doc(&mut conn, EXAMPLE_JSON).unwrap();
    drop(conn);
    close(db);

    let db = reopen();
    let mut conn = db.connect().unwrap();
    let canonical_json = canonical(EXAMPLE_JSON);
    assert_eq!(
        get_doc(&mut conn, GET_JSON),
        Value::String(canonical_json.into()),
        "JSON in + get('json') serves the codec's canonical form"
    );
    let yaml = get_doc(&mut conn, GET_YAML);
    let Value::String(yaml) = yaml else {
        panic!("expected the canonical YAML conversion, got {yaml:?}")
    };
    assert!(
        yaml.contains("id: relate-ontology-example"),
        "JSON in + get() returns the canonical YAML form: {yaml}"
    );
}

/// Open a Native-directory store in a fresh tempdir under `codec`; the
/// returned reopen closure owns the tempdir.
fn native_dir_reopen(codec: SnapshotCodecKind) -> Box<dyn Fn() -> Database> {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().to_str().unwrap().to_string();
    Box::new(move || {
        let _tempdir = &dir;
        Database::open_with(&uri, opts(codec)).unwrap()
    })
}

/// Open a store on a fresh shared `MemoryVfs` under `codec`; the returned
/// reopen closure reuses the same VFS handle, which is what carries the
/// store across open/close (the ontology_store.rs pattern).
fn memory_vfs_reopen(codec: SnapshotCodecKind) -> Box<dyn Fn() -> Database> {
    let vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::new());
    Box::new(move || Database::open_vfs(Arc::clone(&vfs), opts(codec)).unwrap())
}

/// Open a `.rl` bundle in a fresh tempdir under `codec`; the returned
/// reopen closure owns the tempdir.
fn bundle_reopen(codec: SnapshotCodecKind) -> Box<dyn Fn() -> Database> {
    let dir = tempfile::tempdir().unwrap();
    let uri = dir.path().join("graph.rl").to_str().unwrap().to_string();
    Box::new(move || {
        let _tempdir = &dir;
        Database::open_with(&uri, opts(codec)).unwrap()
    })
}

/// Run [`matrix_cell`] under every snapshot codec compiled into this
/// build (Parquet needs the `parquet` feature, so a parquet-less build
/// runs the JSON leg only); `open` builds the store's reopen closure for
/// the codec. The one loop body, over whichever codec set the store kind
/// can host.
fn run_matrix_each(
    open: impl Fn(SnapshotCodecKind) -> Box<dyn Fn() -> Database>,
    codecs: impl Iterator<Item = SnapshotCodecKind>,
) {
    for codec in codecs {
        matrix_cell(&open(codec));
    }
}

/// Every compiled codec this build has.
fn run_matrix(open: impl Fn(SnapshotCodecKind) -> Box<dyn Fn() -> Database>) {
    run_matrix_each(open, SnapshotCodecKind::compiled().iter().copied());
}

/// [`run_matrix`] for store kinds a codec cannot host: the LSM keyspace
/// codec needs a real directory of its own, so the memory-VFS and bundle
/// matrices exclude it by the typed capability, not by its name.
fn run_matrix_stores_without_a_native_root(
    open: impl Fn(SnapshotCodecKind) -> Box<dyn Fn() -> Database>,
) {
    run_matrix_each(open, SnapshotCodecKind::compiled().iter().copied());
}

#[test]
fn native_directory_procedure_matrix_compiled_codecs() {
    common::ontology::preview_ontology();
    run_matrix(native_dir_reopen);
}

#[test]
fn memory_vfs_procedure_matrix_compiled_codecs() {
    common::ontology::preview_ontology();
    run_matrix_stores_without_a_native_root(memory_vfs_reopen);
}

#[test]
fn bundle_procedure_matrix_compiled_codecs() {
    common::ontology::preview_ontology();
    run_matrix_stores_without_a_native_root(bundle_reopen);
}

/// ADR-0120 §4/§8 through the procedure path: the first `db.ontology.set`
/// rotates the active WAL segment to `MDBWAL04`; segments created while
/// the ontology is held stay `MDBWAL04`; after `db.ontology.drop()` +
/// checkpoint + WAL recycle the manifest is format_version 7 (Parquet) /
/// graph.json carries no `ontology` field at value_encoding 4 (JSON), the
/// markdown sidecar manifest publishing the ontology by the JSON
/// envelope's inline rule (ADR-0406 §3), and new segments are `MDBWAL03`
/// again.
///
/// `ontology_store.rs` pins the same transitions through the facade; this
/// is the Done-when coverage through Cypher, including the pre-checkpoint
/// rotation the facade test does not observe.
#[test]
fn procedure_driven_format_transitions() {
    common::ontology::preview_ontology();
    for &codec in SnapshotCodecKind::compiled() {
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap().to_string();

        let db = Database::open_with(&uri, opts(codec)).unwrap();
        let mut conn = db.connect().unwrap();
        // A fresh store is the plain format: one MDBWAL03 segment.
        assert_eq!(magics(dir.path(), codec), vec![*b"MDBWAL03"]);

        // The first set rotates the active segment to MDBWAL04, before any
        // checkpoint runs.
        set_doc(&mut conn, DOC_YAML).unwrap();
        let segments = segment_magics(dir.path(), codec);
        assert_eq!(
            segments.last().unwrap().1,
            *b"MDBWAL04",
            "the first set rotated the active segment to MDBWAL04: {segments:?}"
        );

        // Segments created while the ontology is held stay MDBWAL04, and
        // the checkpoint publishes the ontology. The node carries a
        // `name` because the markdown leg needs it: every vault node
        // needs its label's unique key property (ADR-0406 §2).
        conn.query("CREATE (:Widget {id: 1, name: 'Widget'})")
            .unwrap();
        db.checkpoint().unwrap();
        assert!(
            magics(dir.path(), codec).iter().all(|m| m == b"MDBWAL04"),
            "every segment is MDBWAL04 while the ontology is held"
        );
        assert_checkpoint_format(dir.path(), codec, ExpectedOntology::Held);

        // Drop through the procedure, checkpoint, recycle: the store is
        // back at the plain format.
        conn.query("CALL db.ontology.drop()").unwrap();
        db.checkpoint().unwrap();
        assert_checkpoint_format(dir.path(), codec, ExpectedOntology::Absent);
        assert_eq!(magics(dir.path(), codec), vec![*b"MDBWAL03"]);

        // Segments created after the recycle are MDBWAL03 again.
        conn.query("CREATE (:Widget {id: 2, name: 'Widget2'})")
            .unwrap();
        let segments = segment_magics(dir.path(), codec);
        assert_eq!(segments.last().unwrap().1, *b"MDBWAL03");

        // And the empty state survives a reopen, observed through Cypher.
        drop(conn);
        drop(db);
        let db = Database::open_with(&uri, opts(codec)).unwrap();
        let mut conn = db.connect().unwrap();
        assert_eq!(get_doc(&mut conn, GET_YAML), Value::Null);
        assert_eq!(magics(dir.path(), codec), vec![*b"MDBWAL03"]);
    }
}
