### Fixed

- A chained `=~` is now the ordinary syntax error instead of silently
  answering a comparison nobody wrote: `RETURN 'abc' =~ 'a' =~ 'b' AS x`
  used to return `false` — the AND-folded chain
  `('abc' =~ 'a') AND ('a' =~ 'b')` — and
  `RETURN false ENDS WITH 0 =~ 'a' AS x` used to return `null`. Both now
  fail with `parse error: unexpected token "=~"`, the same rejection a
  doubled string predicate such as
  `RETURN 'abc' CONTAINS 'b' CONTAINS 'c' AS x` already reports, matching
  the reference parser (the grammar makes `=~` an advanced comparison
  operator alongside `CONTAINS`/`IN`, a single optional suffix that never
  chains). A single `=~`, the string predicates and the chainable simple
  comparisons (`1 < 2 < 3`) are unchanged, as is the simple-CASE
  `WHEN =~ <regex>` operand.
