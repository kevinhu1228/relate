### Fixed

- `ORDER BY`, `min()` and `max()` on `DURATION` values now rank by approximate
  length (the Cypher manual's fixed conversion: year = 365.2425 days, month =
  30.436875 days, day = 24h) instead of the internal `(months, days, nanos)`
  storage order. Duration equality and the always-null strict comparisons
  (`<`, `>`, `<=`, `>=`) are unchanged.
