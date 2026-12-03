### Added

- Node client (`@relate/relate`): `Database#close()` and
  `Connection#close()` release a handle — `db.close()` is the one way a
  file store becomes reopenable in the same process, `conn.close()`
  rolls back an open transaction. Both idempotent; calls on closed
  handles throw `ClosedError`, and a synchronous call during an
  in-flight async query throws `SyncRefusalError` (both caught with
  `instanceof`, like Go's `ErrClosed`); a garbage-collected handle is
  closed by a finalizer as the safety net.
