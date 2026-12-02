### Fixed

- A variable imported through `CALL (x) { ... }` is an outer value inside the
  body, so a quantified-path predicate may read it instead of failing with
  `NonLocalGroupVariableReference`.
