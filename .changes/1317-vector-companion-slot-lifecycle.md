### Fixed

- A vector index dropped and re-created on the same label and property
  with another dimension uses its binary companion again instead of
  silently running the exact scan, and a cancelled or timed-out statement
  that is building the companion stops at the next chunk boundary.
