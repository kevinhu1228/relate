### Fixed

- Typed request parameters on `relate serve` bind the Cypher type their
  `$type` tag names instead of silently degrading: a temporal parameter
  (`Date`, `Time`, `LocalTime`, `LocalDateTime`, `OffsetDateTime`,
  `ZonedDateTime`, `Duration`) binds its temporal type (not its ISO
  STRING), a `UUID` parameter binds `UUID` (not STRING), and a `Vector`
  parameter honors its `coordinatesType` — `vector([1,2,3],3,INT8)`
  lands a `VECTOR` with INTEGER8 coordinates, not `LIST<FLOAT>`
  (ADR-0743). `relate push` into a served remote now keeps every pushed
  property's Cypher type, as its spec always claimed.

### Changed

- Under a typed request content type (`application/vnd.neo4j.query` and
  its versioned family), payload shapes now match the Query API wire
  contract: `Integer`/`Float` and Vector coordinates must be JSON
  strings, a `Point` must be its EWKT string (the legacy
  `{coordinates, crs}` object no longer folds to a map), a `Vector`
  must carry its `coordinatesType`, and the non-finite Float spellings
  are exactly `Infinity`/`-Infinity`/`NaN` — anything else is a 400
  naming the parameter and tag. Plain `application/json` requests are
  unchanged.
