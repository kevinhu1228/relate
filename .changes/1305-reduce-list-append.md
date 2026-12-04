### Fixed

- `reduce(s = [], x IN xs | s + [x])` no longer copies the accumulated list
  on every element: appending to a list accumulator in a `reduce` is now
  linear in the element count instead of quadratic. String appends are
  unchanged.
