### Fixed

- A projection item that does not depend on the row — a list or map built from
  constants and parameters, such as `[x IN range(1, 512) | 'a' + toString(x)]`
  carried through `WITH` or `RETURN` — is now evaluated once per statement run
  and shared by every row (ADR-0768), instead of being rebuilt per row. A
  statement that carried such a list across hundreds of thousands of rows was
  refused at the per-allocation expression cap or used gigabytes of memory; it
  now runs in constant memory. Aggregate items, `WHERE` predicates, `UNWIND`
  sources and `ORDER BY` keys still evaluate per row.
