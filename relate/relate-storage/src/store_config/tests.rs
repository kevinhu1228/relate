use super::*;

use crate::vfs::MemoryVfs;

/// One config-bearing memory root: every fixture writes the file
/// through this single spelling so the name never drifts from
/// [`STORE_CONFIG_FILE`].
fn root_with(config: &str) -> MemoryVfs {
    let vfs = MemoryVfs::new();
    crate::atomic_write(&vfs, STORE_CONFIG_FILE, config.as_bytes()).unwrap();
    vfs
}

/// One read of the file on `vfs`, keeping absence visible for the
/// assertions (the open itself reads absence as the default config).
fn read_vfs(vfs: &dyn Vfs) -> Result<Option<StoreConfig>> {
    Ok(read_root(vfs)?.map(|(_, config)| config))
}

/// The refusal text of one read, for the assertions.
fn refused(config: &str) -> String {
    read_vfs(&root_with(config)).unwrap_err().to_string()
}

#[test]
fn an_absent_file_is_none_and_a_minimal_file_parses() {
    assert!(read_vfs(&MemoryVfs::new()).unwrap().is_none());
    let config = read_vfs(&root_with("version: 1\n"))
        .unwrap()
        .expect("a present file parses");
    assert_eq!(config.preview(), PreviewFeatures::none());
    assert_eq!(config.markdown_ontology(), None);
}

#[test]
fn the_v1_keys_parse_to_their_fields() {
    let config = read_vfs(&root_with(
        "version: 1\npreview:\n  - ontology\nmarkdown:\n  ontology: schema/onto.yaml\n",
    ))
    .unwrap()
    .expect("a present file parses");
    assert_eq!(
        config.preview(),
        PreviewFeatures::parse("ontology").unwrap()
    );
    assert_eq!(config.markdown_ontology(), Some("schema/onto.yaml"));
}

#[test]
fn every_invalid_shape_fails_closed_naming_the_file() {
    for (config, needle) in [
        // Unknown keys at both levels: serde names the known ones.
        ("version: 1\nextra: yes\n", "unknown field `extra`"),
        (
            "version: 1\nmarkdown:\n  extra: yes\n",
            "unknown field `extra`, expected `ontology`",
        ),
        (
            "version: 2\n",
            "format version 2 is not one this engine reads",
        ),
        ("preview: [ontology]\n", "missing field `version`"),
        ("version: one\n", "invalid type"),
        ("version: 1\npreview: ontology\n", "invalid type"),
        ("version: 1\npreview: [1]\n", "invalid type"),
        ("version: 1\nmarkdown: 7\n", "invalid type"),
        ("version: 1\nmarkdown:\n  ontology: 7\n", "invalid type"),
        ("- a\n- list\n", "invalid type"),
        (
            "version: 1\npreview: [nope]\n",
            "unknown preview feature 'nope'",
        ),
    ] {
        let error = refused(config);
        assert!(error.contains(needle), "{config:?}: {error}");
        // One prefix, one error class, whatever the failing key.
        assert!(
            error.contains(&format!("store config file {STORE_CONFIG_FILE}:")),
            "{config:?}: the refusal names the file: {error}"
        );
        assert!(
            matches!(read_vfs(&root_with(config)), Err(Error::Storage(_))),
            "{config:?}: every refusal is the storage class"
        );
    }
}

#[test]
fn a_content_free_file_declares_the_default_contract() {
    // Absent and content-free declare the same contract: the grammar's
    // no-value answer, the same one the `.rl` sidecar reads as "clear".
    for config in ["", "  \n", "# only a comment\n\n# another\n"] {
        let config = read_vfs(&root_with(config))
            .unwrap()
            .expect("a present file parses");
        assert_eq!(config.preview(), PreviewFeatures::none());
        assert_eq!(config.markdown_ontology(), None);
    }
}

#[test]
fn a_preview_item_is_one_name_never_a_comma_list() {
    // The typed list resolves item by item: a comma inside an item is
    // one unknown name, and an empty item refuses rather than vanishing.
    assert!(refused("version: 1\npreview: ['ontology,coll-zip']\n")
        .contains("unknown preview feature 'ontology,coll-zip'"));
    assert!(refused("version: 1\npreview: ['']\n").contains("unknown preview feature ''"));
    // The known-names list rides the refusal.
    assert!(refused("version: 1\npreview: [ontology, bogus]\n").contains("known features:"));
}

#[test]
fn the_locator_canonicalizes_through_the_vfs_segment_policy() {
    // Spellings the VFS opens as one file canonicalize to one string.
    for (declared, canonical) in [
        ("ontology.yaml", "ontology.yaml"),
        ("./ontology.yaml", "ontology.yaml"),
        ("schema//vault.yaml", "schema/vault.yaml"),
        ("schema/./vault.yaml", "schema/vault.yaml"),
    ] {
        let config = read_vfs(&root_with(&format!(
            "version: 1\nmarkdown:\n  ontology: '{declared}'\n"
        )))
        .unwrap()
        .expect("a present file parses");
        assert_eq!(config.markdown_ontology(), Some(canonical), "{declared}");
    }
    // Absolute, escaping, empty and backslashed paths refuse.
    for path in [
        "/abs/onto.yaml",
        "C:/onto.yaml",
        "schema/a:b.yaml",
        "../up/onto.yaml",
        "",
        ".",
        "a\\\\b.yaml",
    ] {
        let error = refused(&format!("version: 1\nmarkdown:\n  ontology: '{path}'\n"));
        assert!(
            error.contains("must be a non-empty path relative to the store root"),
            "{path}: {error}"
        );
    }
}

#[test]
fn the_markdown_namespace_is_inert_to_the_reader() {
    // The reader is codec-blind: the namespace parses and carries the
    // locator whatever the store's codec — which codec consults it is
    // the storage dispatch's own fact.
    let config = read_vfs(&root_with("version: 1\nmarkdown:\n  ontology: onto.yaml\n"))
        .unwrap()
        .expect("the namespace is inert, never a refusal");
    assert_eq!(config.markdown_ontology(), Some("onto.yaml"));
}

#[test]
fn an_absent_file_reads_as_the_default_contract() {
    let target = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let config = read(&target).unwrap();
    assert_eq!(config.preview(), PreviewFeatures::none());
    assert_eq!(config.markdown_ontology(), None);
}

#[test]
fn the_carry_writes_the_exact_bytes_of_a_valid_file_only() {
    let config = "# a comment\nversion: 1\npreview: [ontology]\n";
    let source = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    let dest = crate::memory_store_with_codec(crate::SnapshotCodecKind::Json).unwrap();
    carry(&source, &dest).unwrap();
    assert!(
        !dest.vfs().exists(STORE_CONFIG_FILE).unwrap(),
        "no file carries nothing"
    );
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, config.as_bytes()).unwrap();
    carry(&source, &dest).unwrap();
    assert_eq!(
        crate::vfs::read_to_vec(&*dest.vfs(), STORE_CONFIG_FILE).unwrap(),
        config.as_bytes()
    );
    crate::atomic_write(&*source.vfs(), STORE_CONFIG_FILE, b"version: 9\n").unwrap();
    assert!(
        carry(&source, &dest).is_err(),
        "an invalid file refuses the carry"
    );
}

#[cfg(not(target_arch = "wasm32"))]
mod sidecar {
    use super::*;

    /// The open's two steps in order: read and validate, then apply.
    fn import_bundle_sidecar(bundle_path: &std::path::Path, bundle: &dyn Vfs) -> Result<()> {
        match BundleSidecar::read(bundle_path)? {
            Some(sidecar) => sidecar.apply(bundle),
            None => Ok(()),
        }
    }

    /// A fresh bundle at `<dir>/db.rl`, with `sidecar` (when given)
    /// written beside it.
    fn bundle_beside(dir: &std::path::Path, sidecar: Option<&str>) -> crate::vfs::BundleVfs {
        if let Some(sidecar) = sidecar {
            std::fs::write(dir.join(STORE_CONFIG_FILE), sidecar).unwrap();
        }
        crate::vfs::BundleVfs::open_or_create(dir.join("db.rl")).unwrap()
    }

    fn in_band(bundle: &crate::vfs::BundleVfs) -> Option<Vec<u8>> {
        bundle
            .exists(STORE_CONFIG_FILE)
            .unwrap()
            .then(|| crate::vfs::read_to_vec(bundle, STORE_CONFIG_FILE).unwrap())
    }

    #[test]
    fn a_valid_sidecar_lands_in_band_and_is_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let config = "version: 1\npreview: [ontology]\n";
        let bundle = bundle_beside(dir.path(), Some(config));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(config.as_bytes()));
        assert!(!dir.path().join(STORE_CONFIG_FILE).exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOADED_STORE_CONFIG_FILE)).unwrap(),
            config
        );
        // Consumed: a second import is a no-op.
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(config.as_bytes()));
    }

    #[test]
    fn an_empty_sidecar_clears_the_in_band_copy() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert!(in_band(&bundle).is_some());
        for empty in ["", "  \n# only a comment\n"] {
            crate::atomic_write(&bundle, STORE_CONFIG_FILE, b"version: 1\n").unwrap();
            std::fs::write(dir.path().join(STORE_CONFIG_FILE), empty).unwrap();
            import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
            assert_eq!(in_band(&bundle), None, "{empty:?} clears");
            assert!(!dir.path().join(STORE_CONFIG_FILE).exists());
        }
    }

    #[test]
    fn an_invalid_sidecar_refuses_naming_the_host_file_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), None);
        crate::atomic_write(&bundle, STORE_CONFIG_FILE, b"version: 1\n").unwrap();
        std::fs::write(
            dir.path().join(STORE_CONFIG_FILE),
            "version: 1\npreview: [nope]\n",
        )
        .unwrap();
        let error = import_bundle_sidecar(&dir.path().join("db.rl"), &bundle)
            .unwrap_err()
            .to_string();
        let sidecar = dir.path().join(STORE_CONFIG_FILE).display().to_string();
        assert!(
            error.contains(&format!("store config file {sidecar}:")),
            "{error}"
        );
        assert!(error.contains("unknown preview feature 'nope'"), "{error}");
        assert_eq!(in_band(&bundle).as_deref(), Some(&b"version: 1\n"[..]));
        assert!(
            dir.path().join(STORE_CONFIG_FILE).exists(),
            "the sidecar stays"
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn an_edit_racing_the_import_is_left_for_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        let sidecar = BundleSidecar::read(&dir.path().join("db.rl"))
            .unwrap()
            .expect("a sidecar");
        // The user edits the file between the read and the apply.
        let edited = "version: 1\npreview: [ontology]\n";
        std::fs::write(dir.path().join(STORE_CONFIG_FILE), edited).unwrap();
        sidecar.apply(&bundle).unwrap();
        assert_eq!(in_band(&bundle).as_deref(), Some(&b"version: 1\n"[..]));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STORE_CONFIG_FILE)).unwrap(),
            edited,
            "the newer edit stays the sidecar"
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn an_oversized_edit_racing_the_import_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        let sidecar = BundleSidecar::read(&dir.path().join("db.rl"))
            .unwrap()
            .expect("a sidecar");
        // A raced edit past the 64 KiB bound: the read-back fails, and the
        // file is restored rather than left marked consumed.
        let oversized = format!("version: 1\n# {}\n", "x".repeat(70 * 1024));
        std::fs::write(dir.path().join(STORE_CONFIG_FILE), &oversized).unwrap();
        sidecar.apply(&bundle).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(STORE_CONFIG_FILE)).unwrap(),
            oversized
        );
        assert!(!dir.path().join(LOADED_STORE_CONFIG_FILE).exists());
    }

    #[test]
    fn a_previous_loaded_file_is_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOADED_STORE_CONFIG_FILE), "stale").unwrap();
        let bundle = bundle_beside(dir.path(), Some("version: 1\n"));
        import_bundle_sidecar(&dir.path().join("db.rl"), &bundle).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOADED_STORE_CONFIG_FILE)).unwrap(),
            "version: 1\n"
        );
    }
}

/// The published JSON Schema (ADR-0719) agrees with the reader — the
/// drift guard. It never evaluates the schema generally: it reads the
/// schema's own vocabulary, closedness, requiredness, constants and
/// value types at every level and checks the reader agrees with each.
/// It fails closed on any keyword it does not mirror, so the schema can
/// never claim a constraint (a `pattern`, a bound) the guard silently
/// skips — preview names and the locator's path bound are the engine's
/// alone, and the schema carries neither.
#[test]
fn the_published_schema_agrees_with_the_reader() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../schema/relate-yaml-1.schema.json"))
            .expect("the published schema is valid JSON");
    check_level(&schema, &[]);
    assert!(
        accepts(&minimal()),
        "the minimal document omits every optional key"
    );
}

/// The annotation keywords: no validation semantics to mirror.
fn is_annotation(keyword: &str) -> bool {
    matches!(
        keyword,
        "$schema" | "$id" | "title" | "description" | "examples"
    )
}

/// The refusal for a keyword the guard does not mirror: the schema can
/// never claim a constraint the guard silently skips.
fn unmirrored(path: &[&str], keyword: &str) -> ! {
    panic!(
        "{path:?}: the schema uses `{keyword}`, which the drift guard does not \
         mirror — teach the guard or drop the keyword"
    )
}

/// Check one object level of the schema, reached at `path` (the keys
/// from the root), against the reader. Each keyword's check is one arm,
/// so the arms are the mirrored vocabulary.
fn check_level(schema: &serde_json::Value, path: &[&str]) {
    for (keyword, value) in schema.as_object().expect("a schema level is an object") {
        match keyword.as_str() {
            // The level's own kind; its parent's property arm checks it.
            "type" => assert_eq!(value, "object", "{path:?}"),
            // Closedness: an unknown key at this level refuses.
            "additionalProperties" => {
                assert_eq!(value, &serde_json::json!(false), "{path:?}");
                assert!(
                    !accepts(&with_key(path, "drift_guard_probe", serde_json::json!(1))),
                    "{path:?}"
                );
            }
            // Requiredness: dropping a required key refuses; the minimal
            // valid document omits every optional one.
            "required" => {
                for key in value.as_array().expect("required is a list") {
                    let key = key.as_str().expect("a key");
                    assert!(
                        !accepts(&without_key(path, key)),
                        "{path:?}: `{key}` is required"
                    );
                }
            }
            "properties" => {
                for (key, rule) in value.as_object().expect("properties is an object") {
                    check_property(path, key, rule);
                }
            }
            other if is_annotation(other) => {}
            other => unmirrored(path, other),
        }
    }
}

/// Check one property's rule at `path.key`: its example is accepted, and
/// each validation keyword's violation refuses.
fn check_property(path: &[&str], key: &str, rule: &serde_json::Value) {
    let example = rule["examples"][0].clone();
    assert!(!example.is_null(), "{path:?}.{key} carries an example");
    assert!(
        accepts(&with_key(path, key, example)),
        "{path:?}.{key}: its example"
    );
    // An object-typed property is a schema level of its own: a wrong
    // scalar refuses, and `check_level` checks the level's keywords.
    if rule["type"] == "object" {
        assert!(
            !accepts(&with_key(path, key, serde_json::json!("not-a-container"))),
            "{path:?}.{key}: a wrong type"
        );
        let mut nested = path.to_vec();
        nested.push(key);
        check_level(rule, &nested);
        return;
    }
    for (keyword, value) in rule.as_object().expect("a property rule is an object") {
        match keyword.as_str() {
            "type" => {
                let wrong = match value.as_str() {
                    Some("array") => serde_json::json!("not-a-container"),
                    Some("string") => serde_json::json!(7),
                    Some("integer") => serde_json::json!("seven"),
                    other => panic!("{path:?}.{key}: type {other:?} is not mirrored"),
                };
                assert!(
                    !accepts(&with_key(path, key, wrong)),
                    "{path:?}.{key}: a wrong type"
                );
            }
            "const" => {
                let constant = value.as_i64().expect("an integer constant");
                assert!(
                    !accepts(&with_key(path, key, serde_json::json!(constant + 1))),
                    "{path:?}.{key}: only the constant"
                );
            }
            "items" => {
                let item_wrong = match value["type"].as_str() {
                    Some("string") => serde_json::json!([7]),
                    other => panic!("{path:?}.{key}: item type {other:?} is not mirrored"),
                };
                assert!(
                    !accepts(&with_key(path, key, item_wrong)),
                    "{path:?}.{key}: a wrong item"
                );
                for item_keyword in value.as_object().expect("items is an object").keys() {
                    if item_keyword != "type" && !is_annotation(item_keyword) {
                        unmirrored(path, item_keyword);
                    }
                }
            }
            other if is_annotation(other) => {}
            other => unmirrored(path, other),
        }
    }
}

/// The smallest document the reader accepts.
fn minimal() -> serde_json::Value {
    serde_json::json!({ "version": FORMAT_VERSION })
}

/// The object at `path` inside `document`, each missing level created
/// empty — the one path walk both document builders share.
fn level_mut<'a>(
    document: &'a mut serde_json::Value,
    path: &[&str],
) -> &'a mut serde_json::Map<String, serde_json::Value> {
    let mut level = document;
    for segment in path {
        level = level
            .as_object_mut()
            .expect("an object level")
            .entry(segment.to_string())
            .or_insert_with(|| serde_json::json!({}));
    }
    level.as_object_mut().expect("an object level")
}

/// The minimal document with `key` set to `value` at `path`.
fn with_key(path: &[&str], key: &str, value: serde_json::Value) -> serde_json::Value {
    let mut document = minimal();
    level_mut(&mut document, path).insert(key.to_string(), value);
    document
}

/// The minimal document with `key` removed at `path` (the level itself
/// present, so a required key's absence is the only change).
fn without_key(path: &[&str], key: &str) -> serde_json::Value {
    let mut document = minimal();
    level_mut(&mut document, path).remove(key);
    document
}

/// The reader's verdict on one document (JSON is YAML).
fn accepts(document: &serde_json::Value) -> bool {
    parse(document.to_string().as_bytes(), STORE_CONFIG_FILE).is_ok()
}
