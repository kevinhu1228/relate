### Added

- `CypherValue` carries the UUID kind (ADR-0747): a UUID — `uuid()`'s
  result or a stored UUID property — now keeps its type across every
  surface instead of degrading to a string. The HTTP typed response tags
  it `{"$type":"UUID","_value":"<canonical hyphenated text>"}` where it
  tagged `STRING` before, and `columnTypes` stamps `UUID`. Python binds
  `uuid.UUID` parameters as the UUID kind (so they now compare equal to
  stored UUID properties) and returns `uuid.UUID` results; the C ABI
  gains the additive `RELATE_V_UUID` kind with `relate_value_string`
  serving the text, read by the Go/Java/JavaScript/Swift/.NET clients
  into their natural UUID types.

### Fixed

- JSON and markdown checkpoints no longer degrade a stored UUID property
  to a STRING on disk: the property round-trips under a `uuid` tag, and
  a checkpoint whose content carries a UUID stamps `value_encoding: 4`
  (a store that old binary refuses closed at its gate rather than
  misreading — the WAL and Parquet paths already kept UUIDs). CLI
  table/CSV output renders UUID cells unquoted, and the Cypher literal
  form is `uuid('…')`.
