### Fixed

- Vector SEARCH on a BINARY-quantized index (the DDL default) now returns the
  exact top-k up to the RaBitQ estimator's stated error on every distribution:
  the companion rescored every row whose upper bound reaches the window
  instead of capping the rerank, so unstructured data degrades toward the
  exact scan rather than silently dropping neighbours. Returned scores stay
  exact, and `vector.default_search_expansion_factor` must now be positive
  and at most 1000 (ADR-0784).
