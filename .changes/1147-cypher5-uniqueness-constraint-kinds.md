### Fixed

- `relate pull` from a Neo4j 5.x source (default language Cypher 5) now
  copies node and relationship uniqueness constraints: the Cypher 5
  spellings of the `SHOW CONSTRAINTS` `type` column (`UNIQUENESS`,
  `RELATIONSHIP_UNIQUENESS`) parse to the same DDL as their Cypher 25
  renames instead of being skipped as unsupported kinds. The pulled store
  refuses duplicate keys again, and `relate push` from it derives its
  merge keys from those constraints instead of planning every row as
  `(unkeyed)`.
