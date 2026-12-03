### Fixed

- A failed multi-statement run reported `"committed": 0` whenever an open
  `.begin` transaction was open, even when earlier statements had already
  committed (an autocommit statement or an earlier committed
  `.begin`…`.commit` block). The field now states the true durability
  partition: autocommit statements and committed blocks count, a block
  closed by `.rollback` counts none of its statements, and the statements
  of the still-open transaction — from its `.begin` on — are not durable.
  The stderr line partitions the same way:
  `3 completed (1 committed, 2 in the open transaction, not committed)`,
  with rolled-back slices reading `2 rolled back`.
