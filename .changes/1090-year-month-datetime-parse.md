### Fixed

- `datetime('2024-02')` and `localdatetime('2024-02')` (year-and-month-only
  strings) parse as year and month — `2024-02-01T00:00:00Z` and
  `2024-02-01T00:00:00` — instead of reading the `-02` as a zone offset and
  defaulting the month to January (`2024-01-01T00:00:00-02:00`).
