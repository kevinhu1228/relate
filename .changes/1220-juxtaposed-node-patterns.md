### Fixed

- MATCH patterns juxtaposing two node patterns after a quantified
  relationship (`(a)-[:R]-{0,1}(b) (c)`, the legacy `[:R*1..2]` alike),
  beside or inside a quantified path pattern, under a selector or a path
  mode, now fail with the reference engine's `Juxtaposition is currently
  only supported for quantified path patterns` instead of executing; the
  plain adjacent-node spelling moves to the same message, and the comma
  form and the legal node↔group, group↔group juxtapositions are
  unchanged.
