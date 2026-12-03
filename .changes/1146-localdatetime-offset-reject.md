### Fixed

- A `localdatetime` or `localtime` string carrying an offset or zone is
  now a parse error instead of a silently dropped zone
  (`localdatetime('2024-02-29T10:15+02:00')`), matching the reference
  engine. A compact time's fraction tail must be a pure digit run.
