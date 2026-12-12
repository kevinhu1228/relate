### Fixed

- Live read-only readers (`--read-only=live`, including MCP `read_cypher`) and
  concurrent queries no longer return transient incomplete projections (`null`
  `OPTIONAL MATCH` results or missing matches) on the first visibility of a
  newly interned relationship type, label, or property key, or across a
  follower gap reload.
