### Fixed

- An expression that starts with a parenthesised operand followed by a
  subtraction — for example `WITH 5 AS l2 RETURN (l2) - 3` or
  `(l2) - (avg(m))` — no longer fails with `expected -> or -`: the `-`
  was read as the start of a relationship pattern. It now evaluates as
  a subtraction; real patterns such as `WHERE (a)-[:R]->(b)` and
  `[(a)--(m) | m.x]` are unaffected.
