### Fixed

- A `LOAD CSV` row variable is visible to the later clauses of a `CALL () { … }` /
  `CALL (*) { … }` / `CALL (x) { … }` body; it was reported as undefined.
