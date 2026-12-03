### Changed

- A FLOAT16 or BFLOAT16 vector now holds two bytes per coordinate in memory and
  in the durable form instead of four (ADR-0736): the value keeps its 16-bit
  family, the scan converts in place, and the packed `f32` search matrix
  declines such a vector rather than copy it back to four bytes. A store written
  by an earlier build, which kept these vectors as `f32`, still opens and
  narrows them exactly. FLOAT32 stays the stored type when no kind is declared
  until the recall gate of that ADR passes; declared kinds are never narrowed.
