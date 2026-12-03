### Fixed

- Zoned `datetime` plus or minus a duration across a DST change now
  re-resolves the UTC offset in the value's zone instead of keeping the old
  one: the duration's month/day components move the wall clock civilly
  (same local time on the new day, at the zone's own offset there), and
  the sub-day components move the instant (the wall time follows the
  offset change). Values in offset-only zones (`Z`, `+01:00`, `GMT+03:00`)
  are unchanged.
