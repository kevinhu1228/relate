### Fixed

- A temporal value on the right of `IN` is now the compile-time type
  mismatch (`IN requires a list, got a temporal value`) live Neo4j
  reports, instead of answering `false` — the temporal constructor
  family's declared result domain is never a list, so `1 IN
  date('2024-02-29')` and every constructor spelling reject during
  semantic analysis; list and null right operands keep their answers.
