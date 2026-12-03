### Changed

- `CALL db.ontology.set` accepts a document whose `schema` URL names any
  released Ontology Graph Spec version at its canonical base — today
  1.0.0 and 1.1.0 (ADR-0744). An accepted older version is re-stamped:
  the stored canonical form, and the URI `db.ontology.get` returns, is
  always the latest one. Stored 1.0.0-URI documents open, render and
  `apply` like 1.1.0 documents; URLs at any other base — the retired
  draft line, unreleased versions — are refused exactly as before
  (the tolerant spellings of a released version's canonical URI, such
  as a missing `schema.json`, are accepted), and an older version's
  URI never revives its retired members.
