### Fixed

- A cancelled or timed-out query whose cost is a hub-heavy shortest-path
  search now returns within about a millisecond of the cancel instead of
  running up to half the search past it (ADR-0757).
