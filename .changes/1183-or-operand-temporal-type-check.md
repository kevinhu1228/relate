### Fixed

- A temporal constructor call as a boolean-operator operand
  (`RETURN date('2024-02-29') OR true`) now rejects at compile time with
  `Type mismatch: expected Boolean but was Date`, as the reference
  server's semantic analysis does, instead of answering `true` when the
  absorbing-constant fold skipped the operand (or failing at runtime);
  a temporal value through a variable or a parameter keeps its runtime
  behavior.
