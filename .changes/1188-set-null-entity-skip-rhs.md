### Fixed

- SET on a null entity no longer evaluates the item's right-hand side:
  `OPTIONAL MATCH (n:Person {name:'nobody'}) SET n.age = 1/0` now
  succeeds as a no-op (the whole right-hand side is skipped, matching
  Neo4j) instead of failing with `type error: / by zero`. The same skip
  covers the `+=` map form and the dynamic label/property-key payloads
  of SET and REMOVE, and a null-target item no longer fails while a
  sibling item in the same SET clause still applies. A present target
  evaluates the right-hand side exactly as before. A non-entity target
  of the map forms (`SET x = <map>` / `SET x += <map>`) now fails with
  the runtime type error, matching Neo4j's per-row rejection, instead
  of a syntax-class error.
- A SET/REMOVE label list (or a MERGE `ON CREATE`/`ON MATCH` item)
  carrying the `$any()` quantifier is now rejected at validation time
  regardless of rows, matching Neo4j's parse-time rejection — a
  zero-row `MATCH (n:NoSuch) SET n:$any([1])` now fails instead of
  silently passing, and a null-target row can no longer skip the
  rejection.
