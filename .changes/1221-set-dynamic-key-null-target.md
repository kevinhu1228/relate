### Fixed

- `SET n[expr] = v` / `REMOVE n[expr]` on a null entity now evaluates the
  dynamic property key, so a wrong-typed runtime key (e.g. an INTEGER or
  NULL) raises the property-key type error instead of being silently
  ignored; the right-hand side value stays skipped on a null target.
