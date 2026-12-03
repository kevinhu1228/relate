### Added

- Python: `Connection.memory_usage()` returns the engine's logical memory
  charge as a `relate.MemoryUsage(used, limit)` named tuple — the live
  graph and index bytes the logical graph size limit is enforced on, not
  process RSS (a vector payload is a 16-byte header plus its packed bytes).
