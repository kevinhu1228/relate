### Fixed

- A statement that deletes a node and then, in a later clause, deletes its
  remaining relationships — `MATCH (a)-[r]->(b) DELETE a DELETE r` — now
  succeeds, as in Neo4j: the `DeleteConnectedNode` check runs when the
  statement's writes close, not at the node delete. A node still related
  at that point fails with the same `ConstraintVerificationFailed:
  DeleteConnectedNode` error as before, and `DETACH DELETE` is unchanged.
