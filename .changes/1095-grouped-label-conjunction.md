### Fixed

- A node or relationship pattern whose label expression nests a
  parenthesised conjunction under `&` — for example
  `MATCH (n:(City&Person)&City)` — no longer matches every node: the
  requirement was dropped entirely, so such a query returned the whole
  population instead of only the nodes carrying every label of the
  chain. The grouped spelling now plans and answers exactly like the
  flat `A&B&C` chain.
- A relationship pattern whose types are a conjunction — `[:A&B]` or
  the legacy `[:A:B]` — no longer matches every relationship: it
  answers no relationship, as the reference engine does.
