### Fixed

- `relate push` now writes to Neo4j 2026.04: every write batch used to be
  sent as `Content-Type: application/vnd.neo4j.query.v1.2`, which that
  server rejects with HTTP 415 (the UUID typed-JSON dialect only arrives
  with Neo4j 2026.07) — so `push` could not write to it at all while
  `pull` worked. Each batch is now sent at the lowest typed-JSON version
  that carries its values (base types as v1.0; a batch carrying a VECTOR
  as v1.1, Neo4j 2025.11; a UUID as v1.2, 2026.07), and a server that
  still rejects the dialect fails that batch loudly, naming the media
  type and the value type that gated it.
