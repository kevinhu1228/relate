### Added

- `new RelateDb` and `RelateDb.open` take an `options` object for the
  engine knobs other surfaces read from environment variables
  (`maxTraversalDepth`, `expressionMemoryLimit`, `expressionMemoBudget`,
  `logicalGraphSizeLimit`, `concurrentLogicalWorkspaceLimit`, `safeMode`).
  An unknown key or a value the engine refuses throws at the open.
