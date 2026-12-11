### Fixed

- `--safe` no longer refuses `EXPLAIN` of an unbounded read (or of a
  label-less `CREATE`): `EXPLAIN` executes nothing, so safe mode's shape
  rules do not apply to it, over the CLI, MCP `read_cypher` and every other
  surface. `PROFILE`, which runs the statement, and a plain unbounded read
  stay refused. (#1813)
