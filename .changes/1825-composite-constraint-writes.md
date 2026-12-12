### Fixed

- Writes to nodes under a composite `NODE KEY` or `UNIQUE` constraint are
  much faster. An update of a property the constraint does not name no
  longer re-runs its uniqueness checks (160k nodes: an unrelated `SET`
  from 21-32 s to under a second), and a composite uniqueness probe
  verifies candidates without re-reading their properties (creating 160k
  composite-keyed nodes roughly twice as fast). Violations are refused
  as before.
