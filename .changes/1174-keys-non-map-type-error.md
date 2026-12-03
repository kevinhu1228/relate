### Fixed

- `keys()` over a runtime value outside the map, node and relationship
  family — a temporal, a point, a UUID, a vector, a byte array, a path, a
  projected scalar, a bound parameter — now raises the type error Neo4j
  raises, `Type mismatch: expected Map, Node or Relationship but was
  <Type>` naming the value's own type, instead of silently returning
  null. `keys(null)` still answers null, and maps, nodes and
  relationships keep listing their keys.
