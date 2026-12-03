### Fixed

- A doubled `IS` in a pattern element (`[ IS IS !DIRECTED]`, `( IS IS !A)`)
  now parses: the first `IS` binds the element variable and the second
  introduces the label expression, the reading Neo4j gives the form. A
  doubled `IS` with nothing that can continue a label expression
  (`[ IS IS]`) still reads as the introducer plus a label named `IS`.
