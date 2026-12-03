### Fixed

- `EXISTS { … }` over a void procedure call now answers `true` and a
  `COUNT { … }` body counts the rows the call passed through, as Neo4j
  does: a body concluding in a void call (`CALL db.awaitIndexes()`) kept
  its rows dropped before — the fold read the terminal call's empty unit
  result (a statement-boundary fact) as the body's rows, so
  `RETURN EXISTS { CALL db.awaitIndexes() } AS e` answered `false` and
  `RETURN COUNT { MATCH (n) CALL db.awaitIndexes() } AS c` counted `0`.
  A lone void-call body now keeps its one unit row (`e = true`, `c = 1`)
  and a void call after other clauses keeps the driving rows
  (`c = <row count>`); a hand-built IR expression-subquery body with a
  write is now refused in `COUNT`/`COLLECT` too, with the planner's
  message.
