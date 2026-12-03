### Fixed

- `CALL { … } IN TRANSACTIONS` bodies that both read and write the graph now run one execution per row, so each execution observes the writes of the earlier executions of its batch — matching Neo4j at every batch size. Previously a read inside the body saw either no other execution's writes (a read before the write) or later executions' writes too (a read after the write), depending on clause order; write-only bodies (bulk `CREATE`, the `MERGE` upsert, the scope-clause bulk delete) keep their one-pass-per-batch bulk path, and a body carrying a procedure call runs per row.
