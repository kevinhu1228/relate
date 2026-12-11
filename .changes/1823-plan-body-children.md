### Changed

- `EXPLAIN` and `PROFILE` now show a `WHEN … THEN … ELSE` conditional's
  branches, and the body of a plain `CALL { … }`, as child operators marked
  by `BodyOf` (they were opaque), so a plan-based read-only gate sees a write
  inside a branch or a `CALL` body. The plan document stays `v1`; body
  children carry no metrics and are skipped by executed-operator walks, and
  statements with these clauses may gain notifications for their bodies.
