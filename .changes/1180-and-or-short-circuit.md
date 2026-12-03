### Fixed

- `AND` and `OR` now stop once the left operand decides the result, so a
  guard on the left protects the right: `WITH 0 AS x RETURN x = 1 AND 1/x
  > 0` returns `false` instead of raising a division by zero, as on Neo4j
  (ADR-0761).
