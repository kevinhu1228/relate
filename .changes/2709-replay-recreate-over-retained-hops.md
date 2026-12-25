### Notes

- Replay hardening: `apply_redo` of a redo stream that deletes a node while its
  relationships are alive, then re-creates the same id in a later commit and
  removes a label, no longer panics with `histogram release without its paired
  bump`. The re-create's degree-histogram bump now follows the adjacency hops
  the id carries, not whether the id's version slot survived the delete. The
  engine's own WAL never holds such a stream (every relationship delete
  precedes the node delete); this covers hand-built and foreign streams.
