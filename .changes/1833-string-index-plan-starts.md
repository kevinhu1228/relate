### Changed

- `EXPLAIN` and `PROFILE` now name the index behind a `STARTS WITH`,
  `CONTAINS` or `ENDS WITH` start: `NodeIndexSeekByRange` for `STARTS WITH`
  on a range-indexed property, and the new `NodeIndexContainsScan` and
  `NodeIndexEndsWithScan` for `CONTAINS` and `ENDS WITH` on a TEXT-indexed
  property (they were shown as `NodeByLabelScan`). The estimate is the
  index's candidate count, so the estimation-miss and eager-aggregation
  notices no longer fire on these starts. The plan document stays `v1`;
  the operators keep the scan's morsel strategy and batch facts.
  A `STARTS WITH` on a TEXT-indexed property with no range index is now
  served from the TEXT index's trigrams (it scanned the label before).
