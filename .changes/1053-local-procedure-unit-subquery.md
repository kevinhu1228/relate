### Fixed

- A call to a local procedure (`DEFINE PROCEDURE`, behind
  `RELATE_PREVIEW=local-callables`) that ends a `CALL { … }` body is a unit
  subquery: its yielded names stay inside the subquery, so sibling subqueries
  may yield the same name and a yielded name no longer collides with an outer
  variable.
