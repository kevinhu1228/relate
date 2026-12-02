---
type: adr
area: engine
claim: 85f4e1b694e7013a86be8bc51cc8a4cac76ed42d
date: 2026-12-02
deciders: Relate maintainers
name: 0752-load-parquet
status: proposed
tags:
  - load
  - parquet
title: LOAD PARQUET reads Parquet files as typed rows, behind a preview gate
REFERENCES:
  - "[[adr/0081-opt-in-load-csv-file-capability]]"
  - "[[adr/0105-optional-parquet-codec]]"
  - "[[adr/0108-load-csv-open-then-verify]]"
  - "[[adr/0371-preview-feature-gating]]"
  - "[[adr/0723-remote-load-csv]]"
  - "[[adr/0731-load-csv-position-functions]]"
---

# 0752: LOAD PARQUET reads Parquet files as typed rows, behind a preview gate

## Context

`LOAD CSV` is the only way a query reads a file. CSV carries no types — every
cell is a string — so a dataset that is already Parquet (a data-science export,
a lakehouse table) has to be converted before a statement can touch it, and a
statement that loads it loses the column types the file declares. The bulk
importer already reads Parquet and maps its columns to Relate values; a query
has no equivalent.

The pieces exist: `LOAD CSV` has a streaming clause, a rooted local-file
policy ([ADR-0081](./0081-opt-in-load-csv-file-capability.md),
[ADR-0108](./0108-load-csv-open-then-verify.md)) and an opt-in remote source
([ADR-0723](./0723-remote-load-csv.md)); the storage layer already carries
the optional Parquet codec ([ADR-0105](./0105-optional-parquet-codec.md)).
What is missing is the clause, a typed reader for it, and the decision that the
capability is governed by the same switches rather than new ones.

## Decision

- **A sibling clause, not a mode of `LOAD CSV`.** `LOAD PARQUET FROM <source>
  AS <row>` binds `row` to a map from column name to typed value, one row per
  Parquet row, in file order. There is no `WITH HEADERS` (the file names its
  columns) and no `FIELDTERMINATOR`. `LOAD CSV` on a `.parquet` source keeps
  failing as a malformed CSV would; the clause's meaning does not change with
  the extension.
- **Same sources, same switches.** The source expression, the rooted local
  files, the per-statement memo, the byte limit and the opt-in remote hook of
  `LOAD CSV` govern `LOAD PARQUET` unchanged: `load_csv_dir` /
  `--load-csv-dir` enable local files, `load_csv_remote` /
  `--load-csv-remote` enable http(s) sources, and one limit (8 MiB default,
  64 MiB ceiling) bounds a source's bytes. No new flag, option or
  environment variable; enabling one capability still enables nothing else.
  A Parquet file's metadata sits at its end, so a source is read whole under
  that limit and decoded from memory; the limit is the bound, as it is for
  CSV. A larger dataset belongs to `relate import`.
- **Streams like `LOAD CSV`.** Rows decode one batch at a time and are
  produced through the same feed spine, so a folding consumer never holds
  the file's rows; only the bounded source bytes are retained. `linenumber()`
  is the 1-based row number within the file and `file()` the source, as for
  CSV ([ADR-0731](./0731-load-csv-position-functions.md)).
- **Typed values.** Integer widths map to integer (an unsigned value past the
  signed range is an error, not a wrap), floats to float, booleans, UTF-8
  strings, date and timestamp columns to the matching temporal values
  (zone-aware timestamps keep their zone), and lists of those to lists. A
  null cell is null. A column of any other type refuses the clause with an
  error naming the column and the unsupported kind; nothing is silently
  dropped or stringified. The mapping follows the importer's, kept in step
  by a test over the same fixture file.
- **Engine-worded errors, no leak.** As for CSV, a failure never carries the
  path, URL or an OS or decoder message: an unavailable source, a file that is
  not Parquet, a corrupt footer or row group, and an unsupported column each
  have one authored message. The one datum named is a column name from the
  file, the user's own data.
- **A build feature, off the wasm target.** The reader lives in the executor
  behind a `parquet` feature that the facade forwards, on by default like the
  storage codec. Arrow and Parquet are already in the engine's dependency
  tree through the storage layer, so no new heavy dependency arrives. A build
  without the feature, and the wasm target, parse the clause and refuse it with
  one error saying Parquet support is not compiled in.
- **Preview gate.** `LOAD PARQUET` is new syntax outside the pinned dialect
  floor, so it parses only under the `load-parquet` entry of the preview
  registry; while off it fails with the authored not-enabled error
  ([ADR-0371](./0371-preview-feature-gating.md)). The gate lifts by a later
  ADR once the surface is settled.

## Alternatives considered

- **Detect Parquet inside `LOAD CSV`.** Rejected: the clause name promises
  text records and string cells, `WITH HEADERS` and `FIELDTERMINATOR` have no
  meaning for a typed file, and an extension sniff would change a statement's
  result type by file name.
- **A `CALL load.parquet(...)` procedure.** Rejected: procedure results
  materialise, and a load that streams for CSV would not for Parquet.
- **A host-supplied Parquet decoder, like the remote fetcher.** Rejected: the
  dependency is already in the engine tree, a local file is the engine's own
  business, and a hook per format multiplies host work for no isolation gain.
- **Chunked or range reads past the byte limit.** Deferred: it needs the
  remote hook to grow a range contract and a streaming source type. The
  limit matches CSV; `relate import` covers the large case.

## Consequences

- One more clause across the parser, front end, planner and executor, kept
  to the `LOAD CSV` shapes so a reader of one reads the other.
- The CSV byte limit now also sizes Parquet sources; a compressed file is
  limited by its compressed size and may decode to far more rows than a CSV
  of the same limit, so the per-statement memory pool applies as it does to
  any produced rows.
- Two Parquet-to-value mappings exist (this one and the importer's) until
  the importer can depend on a shared home; a test pins them together.
- Column pruning and row-group filtering are not attempted; every column of
  every row is decoded.
