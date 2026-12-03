### Fixed

- `toString()` of a float now returns Java's `Double.toString` form, as
  Neo4j does: scientific notation when `|d| >= 1e7` or `|d| < 1e-3`
  (`toString(1.0E10)` is `"1.0E10"`, `toString(1.0E-4)` is `"1.0E-4"`,
  `toString(12345678.5)` is `"1.23456785E7"`), plain decimal in between.
  The coordinates in `toString(point(...))` follow the same rule, and so
  do `toStringOrNull()` and `toStringList()` elements. Bare float values,
  string concatenation and wire encodings are unchanged.
