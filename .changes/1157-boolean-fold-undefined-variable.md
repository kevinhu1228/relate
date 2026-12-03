### Fixed

- `true OR zz` / `false AND zz` with an undefined variable `zz` is now
  rejected (`Variable 'zz' not defined`) instead of silently evaluating to
  `true`/`false` — this now matches a RETURN projection item, either
  operand order, and a quantifier's own predicate, the positions a prior
  fix for the `WHERE`-clause case didn't cover.
