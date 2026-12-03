### Fixed

- Procedure calls inside nested bodies are judged by their call site, as
  Neo4j judges them: a non-void `CALL` without `YIELD` inside a
  `CALL { … }` body, a `WHEN`/`ELSE` arm or an `EXISTS`/`COUNT`/`COLLECT`
  body now fails with the missing-`YIELD` error (42N25) instead of
  silently running — a nested body never inherits the standalone-call
  exemption, not even a naked `CALL { … }` as the whole statement — and
  a body stage followed by `NEXT` (its `UNION` arms included, in a
  `CALL { … }` body, a `WHEN` arm or an expression subquery alike) can no
  longer conclude with `CALL … YIELD` (the incomplete-query error, 42N71).
  A body's final stage keeps the lone-call leniency, and a void call
  without `YIELD` still concludes any stage.
