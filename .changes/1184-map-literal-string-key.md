### Fixed

- A quoted string-literal key in a map-literal expression (`RETURN
  {'a': 1}`) is now a syntax error instead of returning `{a: 1}`,
  matching Neo4j — a Cypher map key is a name (identifier, keyword, or
  backticked). Identifier, backticked and keyword keys are unchanged,
  as are pattern property maps (`CREATE (n {'a': 1})`). The vector
  index `OPTIONS` reference now spells the nested `indexConfig` keys
  backticked (`` `vector.dimensions` ``), the spelling the map-literal
  grammar accepts — a single-quoted nested key is a syntax error, as in
  Neo4j.
