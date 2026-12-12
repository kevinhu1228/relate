### Changed

- Opening a store from a checkpoint now holds less memory: each restored
  node's property storage is sized to its property count instead of the
  next power of two. On a 1.5M-node test store averaging 8.6 properties
  per node, property storage fell from about 1.0 GB to 0.67 GB. Writes to
  a restored node grow its storage as before.
