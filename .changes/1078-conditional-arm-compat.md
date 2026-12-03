### Fixed

- A conditional whose arms disagree on what they do — one returns rows,
  another updates the graph or finishes, a third only reads — is now
  refused at plan time with
  `SyntaxError: IncompatibleConditionalQuery: conditional arms must either all return rows or all update the graph`,
  matching Neo4j's 42N3A. Same-class arms (all returning, all updating
  or `FINISH`, or all read-only such as two reading `CALL … YIELD`
  arms) compose as before, and a lone arm of any class still runs.
