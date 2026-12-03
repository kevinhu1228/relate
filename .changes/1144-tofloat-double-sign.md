### Fixed

- `toFloat()`/`toFloatOrNull()` (and `toFloatList()` string elements) no
  longer fold a second leading sign into the parsed value:
  `toFloat('--1')` and `toFloat('+-1')` return null now, as in Neo4j,
  instead of `1.0`/`-1.0`.
