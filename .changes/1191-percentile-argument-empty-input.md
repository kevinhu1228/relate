### Fixed

- An invalid `percentileCont`/`percentileDisc` argument — a number
  outside [0, 1] — now raises the range rejection over an empty
  aggregation input too (keyless or keyed), instead of answering null;
  valid arguments, 0.0 and 1.0 included, keep the null answer.
