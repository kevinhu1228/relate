### Fixed

- A present sub-second component field in a temporal map now replaces the
  base's sub-second part instead of adding to it, matching Neo4j:
  `datetime({epochMillis: 3, nanosecond: 2})` answers
  `1970-01-01T00:00:00.000000002Z` (was `.003000002Z`) and
  `datetime({epochMillis: 3, microsecond: 2})` answers `.000002Z` (was
  `.003002Z`) — the epoch instant contributes only its whole seconds once
  a group is named. The same replace rule now holds over an embedded
  temporal source, and a truncation keeps the sub-second groups its unit
  names (`{truncate: 'millisecond', microsecond: 5}` keeps the
  milliseconds) while a field at or above the unit replaces the whole
  part. With no sub-second field every value reads exactly as before.
