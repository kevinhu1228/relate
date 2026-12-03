### Fixed

- A `NEXT`-chain column beside an aggregate (`RETURN c0 - count(*)`) now
  errors with `AmbiguousAggregationExpression` unless repeated as a
  grouping key, matching Neo4j; Relate previously accepted it.
