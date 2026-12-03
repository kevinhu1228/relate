### Notes

- WGS-84 `point.distance` parity is pinned as a band, not bits: the
  engines' haversines are operation-for-operation identical (same
  conversion order, same grouping, same `2·atan2(√α, √(1−α))` ending,
  same 6,378,140 m radius — verified by a bit-level trace against live
  Neo4j 2026.09), and the last digits of near-antipodal answers follow
  the trig library, not the formula (the reference JVM's `Math.sin` is
  1 ULP below the correctly-rounded value at near-π/2 arguments; every
  libm Relate targets returns the correctly-rounded one). The
  well-conditioned pair is bit-exact against the reference and asserted
  so; the near-antipodal band is asserted to tolerance.
