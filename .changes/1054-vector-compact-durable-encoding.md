### Changed

- A vector is now stored as its packed buffer instead of one JSON number per
  coordinate: a family tag and the little-endian coordinate bytes as base64, in
  the WAL, the Parquet checkpoint and the JSON snapshot (ADR-0735). On a
  10,000 x 384 FLOAT32 store the checkpoint shrinks from 63 MB to 21 MB and the
  peak memory while opening drops from 306 MiB to 82 MiB (Parquet) and from 441
  MiB to 54 MiB (JSON). Stores written by earlier builds still open and are
  rewritten at the next checkpoint; the new format is refused by older
  binaries.
