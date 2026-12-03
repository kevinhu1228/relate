### Changed

- A range filter on an unindexed key whose bound is a parameter
  (`WHERE p.age > $min`) is now priced from the parameter's value and the
  key's observed minimum and maximum, instead of a fixed third of the
  label, so the planner picks the cheaper start for selective and
  unselective values alike. A cached plan priced from a value is
  re-checked on every hit and re-planned when a later value's selectivity
  falls in another factor-of-two bucket; a template that keeps moving
  settles after a bounded number of re-plans. `EXPLAIN` with parameters
  shows the same estimate the executed plan uses (ADR-0712).
