### Fixed

- The calendar `…Of…` component accessors of a negative duration now read
  the truncated remainder of the stored component, matching Neo4j:
  `duration('P-10M').monthsOfYear` answers `-10` where it answered `2`,
  `duration('-P5M').quartersOfYear` answers `-1` (was `2`),
  `duration('-P5M').monthsOfQuarter` answers `-2` (was `1`), and
  `duration('-P20D').daysOfWeek` answers `-6` (was `1`). Positive
  durations and every other duration accessor read exactly as before.
