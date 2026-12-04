### Changed

- Full-text SEARCH and the `db.index.fulltext.query*` procedures read
  the index's posting lists instead of walking every indexed document:
  a term no document holds, or one few documents hold, no longer costs
  a scan of the whole population, and repeated scans of one index inside
  a statement (growth rounds, combined sources, driven rows) stop
  re-scanning the population per row. Scores and results are unchanged.
