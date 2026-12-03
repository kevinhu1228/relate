### Fixed

- A temporal literal naming second-of-minute 60 (`localtime('00:00:60')`,
  `datetime('2024-02-29T23:59:60')`) is now rejected with the reference
  engine's `Invalid value for SecondOfMinute (valid values 0 - 59): 60`
  instead of being decoded and kept as an invalid `:60` time.
