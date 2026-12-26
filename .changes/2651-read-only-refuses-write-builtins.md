### Fixed

- A read-only open (`--read-only`, an ephemeral `--load` open, a follower) now refuses `CALL db.createLabel(…)` with `WriteOnReadOnlyAccessDatabase`, like `CREATE`, instead of running it as a no-op and answering success. A writable open is unchanged.
