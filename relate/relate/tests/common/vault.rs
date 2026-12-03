//! Markdown-vault fixtures shared by the committed-ontology suites
//! (ADR-0649, ADR-0719): one note per label directory, and the
//! committed ontology document those suites install.

/// One note in its label directory — the vault fixture every committed-
/// ontology test builds from, one spelling.
pub fn vault_note(dir: &std::path::Path, label: &str, title: &str) {
    let directory = dir.join(label);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join(format!("{title}.md")),
        format!("---\ntype: {label}\ntitle: {title}\n---\nbody"),
    )
    .unwrap();
}

/// The minimal vault that carries a committed ontology: one node in one
/// label directory, and [`ONTOLOGY`] committed at `ontology_path`
/// (root-relative; `ontology.yaml` is the default spelling, any other
/// path is a `markdown.ontology` locator's target).
pub fn committed_vault(dir: &std::path::Path, ontology_path: &str) {
    vault_note(dir, "Person", "Ada");
    let file = dir.join(ontology_path);
    std::fs::create_dir_all(file.parent().expect("a file under the root")).unwrap();
    std::fs::write(file, ONTOLOGY).unwrap();
}

/// The committed ontology: Person keyed by `title`, one RANGE index on
/// it, one VECTOR index with options on `embedding`, and a `summary`
/// property the file-edit test's extra index uses. `embedding` is
/// `LIST<FLOAT>` — the vector index stores 3-float lists, and the
/// declared property type binds (the derived constraint is enforced).
pub const ONTOLOGY: &str = r#"schema: https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json
id: vault-schema
version: "1"
nodes:
  person:
    label: Person
    properties:
      title: { type: STRING, key: true }
      embedding: { type: LIST<FLOAT> }
      summary: { type: STRING }
    extensions:
      indexes:
        title_range:
          type: RANGE
          labels: [Person]
          properties: [title]
        embedding_vec:
          type: VECTOR
          labels: [Person]
          properties: [embedding]
          options:
            type: VECTOR
            vector.dimensions: 3
relationships:
  knows:
    type: KNOWS
    from: { node: person }
    to: { node: person }
"#;
