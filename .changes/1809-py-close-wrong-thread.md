### Fixed

- Python DB-API `Connection.close()` called from a non-owner thread no longer
  marks the connection closed after raising `ProgrammingError`
  (`kind="WrongThread"`), keeping the connection usable on its owning thread so
  the owner can continue querying and release the writer lease.
