### Fixed

- `SET`/`REMOVE` of a label on a node reached through another variable
  after a `DELETE` already removed it (same statement) now raises
  `EntityNotFound` instead of silently applying; a label `SET` issued
  before the `DELETE`, and a property write on the deleted node, stay
  accepted as before.
