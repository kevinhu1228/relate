### Fixed

- `avg()` over floats now follows the reference engine's incremental
  average bit for bit instead of a divided sum — `avg([0.1, 0.2, 0.3])`
  returns 0.2, not 0.20000000000000004 — while all-integer samples keep
  the exact divided integer sum, durations and null-skipping are
  unchanged, and the pinned opposite-max-double pair keeps its 0.0
  (degenerate overflow shapes otherwise follow the reference engine,
  e.g. `avg([1e308, 1e308, -1e308])` is -Infinity). Grouped averages
  that merge parallel partial results carry the same last-digit order
  sensitivity `sum()` already has.
