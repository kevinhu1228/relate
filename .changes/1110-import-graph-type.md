### Added

- `relate import --graph-type` installs a graph type derived from the import's
  headers: the id column is the key, every other property is typed and
  optional, and each relationship type gets a pattern. The imported store
  declares its model like a notebook-built one, refuses a mistyped value or a
  duplicate key afterwards, and the import costs the same time and memory as
  without the flag. Conflicting declarations of one label are a validation
  error naming both files.
