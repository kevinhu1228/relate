### Changed

- Full-text `SEARCH` and `db.index.fulltext.query*` now cache each fulltext
  index's inverted corpus at the graph level across statements with selective
  write-dirt invalidation (ADR-0781): after the first committed read warms an
  index, later queries over an unchanged index skip rebuilding the corpus so
  absent and rare terms answer in O(1)/O(df) end-to-end while unrelated writes
  keep cached corpora warm.
