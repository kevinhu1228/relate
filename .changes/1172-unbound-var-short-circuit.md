### Fixed

- An unbound variable inside a short-circuited boolean operand
  (`WHERE true OR zz9.name = 1`, `RETURN false AND zz9.x AS y`) is now
  the compile-time unbound-variable error instead of silently skipping
  the operand and answering rows, matching the reference engine — at
  every expression position, including projection items and their
  ORDER BY / SKIP / LIMIT, `UNWIND` sources, and
  `EXISTS`/`COUNT`/`COLLECT` subquery bodies.
