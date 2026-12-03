### Fixed

- A query ending in a result-returning `CALL { … }` subquery call now fails
  with the incomplete-query error ("query must conclude with RETURN,
  FINISH, an update, or a unit subquery") instead of silently returning an
  empty result, matching Neo4j's conclusion rule; unit subquery calls,
  procedure calls, `CALL { … } IN TRANSACTIONS` conclusions, and every
  `CALL { … }` followed by another clause are unchanged.
