### Changed

- `db.ontology.set`'s document engine is now the published
  `ontology-graph-spec` library (ADR-0744 §4) — the same decode,
  validation and canonical-form semantics Neo4j's own ontology
  procedures run. Generated constraint names and ids follow the
  library (`id_Person_key`, entry id `key_Person_id`); a relationship
  entry without a `type` is a validation error again; a `label` naming
  a different label than `labels.identifier` is carried; an explicit
  `false` shorthand flag is preserved in the stored form and an empty
  `labels` object omitted from it. Validation messages are the
  library's: a `null` inside a `custom` payload, an empty
  existence-constraint property list, a negative endpoint count and a
  `pattern`+`one_of` pair are now refused at validation.
