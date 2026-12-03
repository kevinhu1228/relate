### Fixed

- Zoned `datetime` literals whose wall clock occurs twice on a DST
  fall-back night now resolve at the earlier, pre-transition occurrence
  instead of erroring with `ambiguous datetime`
  (`datetime('2024-10-27T01:30[Europe/London]')` is
  `2024-10-27T01:30:00+01:00[Europe/London]`); an offset written beside
  the bracket still selects its own occurrence, and a spring-forward gap
  still shifts the clock forward
