### Fixed

- `WITH DISTINCT * WHERE …` (and `… ORDER BY … WHERE …`) after a
  `CALL … YIELD` no longer fails with `variable not defined`: the star
  projection now carries the yielded variables into the scope the
  subclauses see, exactly like `MATCH`/`UNWIND` variables. The same fix
  covers `MERGE`-bound variables (`MERGE (n:X) WITH DISTINCT * WHERE
  n.p …`) and `CALL { … }` subquery exports
  (`CALL { … RETURN x AS y } WITH DISTINCT * WHERE x …`), which were
  dropped from that scope the same way.
