### Added

- `SHOW DATABASES YIELD` now exposes Neo4j's verbose id and polled columns —
  `databaseID`, `serverID`, `lastCommittedTxn`, `replicationLag`,
  `currentPrimariesCount`, `currentSecondariesCount`,
  `requestedPrimariesCount` and `requestedSecondariesCount` — with the
  single-primary standalone values; a bare `SHOW DATABASES` keeps its thirteen
  default columns.

### Fixed

- A negative `SKIP`/`LIMIT` after a `SHOW … YIELD` is now rejected at compile
  time as a `SyntaxError`, and a non-string `SHOW DATABASE $name` parameter is
  an `ArgumentError`, matching Neo4j.
