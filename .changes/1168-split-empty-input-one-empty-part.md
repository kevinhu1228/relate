### Fixed

- `split('', '')` now returns `['']` — one empty part — instead of `[]`,
  matching Neo4j's split, which answers an empty input with one empty
  part whatever the separator shape (`split('', [''])` follows it); a
  null separator still returns null, and every non-empty input is
  unchanged.
