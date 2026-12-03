### Added

- The structured plan document (`relate.plan/v1`: Python `consume().plan`, the
  C ABI and the clients over it, MCP) now carries the operator counter groups
  the CLI, HTTP and Bolt output already had, under an operator's `actual`, each
  only when that operator ran: `vector_scan` (`{matrix, value_scan}`, which path
  served a vector `SEARCH` — the packed matrix, or the value sweep it declined
  to), `expand_into` and `hash_join`. The Java client models them as
  `PlanVectorScan`, `PlanExpandInto` and `PlanHashJoin`.
