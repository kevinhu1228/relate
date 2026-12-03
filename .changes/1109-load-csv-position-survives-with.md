### Fixed

- `linenumber()` and `file()` inside `LOAD CSV` now answer after a
  non-aggregating `WITH` (`WITH row RETURN linenumber()`), as Neo4j does, instead
  of returning `null`; an aggregating `WITH` still yields `null` (ADR-0731).
