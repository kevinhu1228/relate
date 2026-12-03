### Fixed

- A uniqueness (`IS UNIQUE` / key) constraint is now checked at each write
  that sets a constrained value, as in Neo4j, not only over the state the
  statement leaves: `CREATE (c:City {name: 'Paris'}) REMOVE c.name` over an
  existing `Paris` now fails with the usual `ConstraintValidationFailed`
  uniqueness error instead of succeeding, and so does a later `UNWIND` row
  duplicating an earlier row's write or a one-`SET` swap of two constrained
  values. A write whose duplicate an earlier clause already deleted or
  changed still succeeds.
