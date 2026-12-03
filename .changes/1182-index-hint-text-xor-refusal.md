### Fixed

- An index hint Neo4j cannot serve is now refused at compile time with the
  unfulfillable-hint error, matching Neo4j: a `USING TEXT INDEX` hint whose
  predicate compares the property against a value known not to be a STRING
  (`n.age = 30`, `n.name IN ['Alice', null]`), and any index hint whose
  property occurs only under `XOR`. Hints reached through `AND`, `OR`, `NOT`
  and parentheses, and TEXT hints against strings or parameters, are
  unchanged.
