### Fixed

- `duration.between` and `duration.inMonths` at a month end now count a
  month only when the end day of month has covered the start day, matching
  Neo4j: `duration.between(date('2024-01-31'), date('2024-02-29'))` is
  `P29D` (was `P1M`) and
  `duration.inMonths(date('2024-01-30'), date('2024-02-29'))` is `PT0S`
  (was `P1M`). Far-year (beyond ±262143) pairs decompose exactly as their
  chrono-range twins, and `inDays` over a datetime pair counts the whole
  days covered in the direction of travel on every path.
