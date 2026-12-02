---
type: adr
area: engine
claim: 7d50467088a2948e3de5771b0491f1a1d1ec9341
date: 2026-11-30
deciders: the maintainers
name: 0734-vortex-row-group-property-base-tier
status: proposed
tags:
  - checkpoint
  - memory
  - parquet
  - storage
title: "Vortex row-group property base tier: promoted node properties load straight from the parquet-wide shards into row-group chunks and replace the compact records"
REFERENCES:
  - "[[adr/0022-id-window-checkpoint-shards]]"
  - "[[adr/0033-compact-live-records-typed-csr]]"
  - "[[adr/0042-graph-memory-limit]]"
  - "[[adr/0070-docker-baseline-loadtest-environment]]"
  - "[[adr/0245-query-latency-baseline-environment-and-gate]]"
  - "[[adr/0534-wide-column-parquet-shards]]"
  - "[[adr/0553-wide-columns-are-the-parquet-checkpoint-format]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0665-vortex-columnar-property-store]]"
  - "[[adr/0703-vortex-store-preview-gate]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
---

# 0734: Vortex row-group property base tier — promoted node properties load straight from the parquet-wide shards into row-group chunks and replace the compact records

## Context

[ADR-0665](./0665-vortex-columnar-property-store.md) asked whether the
checkpoint file and the in-memory property store can be the same object.
The store it produced (gated by [ADR-0703](./0703-vortex-store-preview-gate.md))
answers a smaller question. It is built from the live graph after open
(`VortexStore::from_graph`), reads nothing from the checkpoint, seals a
second copy of the promoted columns beside the compact records
([ADR-0033](./0033-compact-live-records-typed-csr.md)), keeps one
whole-column decoded cache per touched column, has no row groups, rescans
the column for `count`/`min`/`max`, and charges nothing to the
[ADR-0042](./0042-graph-memory-limit.md) counter. On a large dataset it
holds roughly twice the property memory of the compact records alone. An
add-on that costs memory cannot be adopted, whatever it measures on
latency.

Facts this decision rests on:

- **The checkpoint is already columnar and row-grouped.** The parquet-wide
  node parts ([ADR-0022](./0022-id-window-checkpoint-shards.md),
  [ADR-0534](./0534-wide-column-parquet-shards.md),
  [ADR-0553](./0553-wide-columns-are-the-parquet-checkpoint-format.md)) are
  immutable id-window files with 1024-row Parquet row groups, an `id`
  column (strictly ascending, gaps allowed — the row index is not the node
  id), a `labels` list, up to 32 promoted `p_<key>` columns (Boolean,
  Int64, Float64, Utf8; null = absent) and a tagged-JSON residual for
  every unpromoted key (lists, maps, temporals, mixed-type keys).
- **Vortex 0.95 supplies the column-store half natively.** The default
  writer emits chunked layouts with per-chunk zone maps; `with_filter`
  prunes chunks from them (measured: a sorted range filter pruned 30 of 31
  splits, a clustered string equality 28 of 31, a random column none); a
  filter that matches nothing is answered from file statistics without
  starting a split; `with_limit` stops producing rows (splits already in
  flight still run); `with_row_indices` and `with_row_range` touch only the
  splits that hold the requested rows. There is no official Parquet loader
  crate: the supported path is Parquet reader → Arrow `RecordBatch` →
  `from_arrow_record_batch` → write strategy.
- **Readers of node properties are many.** About twenty sites read
  `LiveNode.props` directly (materialization and export, the checkpoint
  writer, index and statistics builds, mutation copy-on-write, the write
  overlay, memory accounting, restore). The `PropStore` seam covers point
  reads, batched filters, equality, folds and grouped counts only.

## Decision

The Vortex store becomes the **base tier for promoted node properties**:
loaded from the checkpoint, organized in row groups, charged to the memory
counter, and the only holder of those properties. The compact records keep
only what the store cannot hold. The store stays opt-in
([ADR-0703](./0703-vortex-store-preview-gate.md)) until the gates below are
met; adoption is a later decision.

1. **Layout: one Vortex table per checkpoint part, one chunk per row
   group per promoted column.** A row group is a fixed row count `G`,
   chosen by measurement and written with `with_row_block_size(G)` and
   `with_data_block_target_bytes(None)` — the default writer coalesces data
   into blocks of about 64k rows, which makes pruning coarse (measured on 2M
   rows: 30 of 31 splits pruned for a sorted range, against 243 of 245 at
   `G = 8192`, 1943 of 1954 at `G = 1024`). `G` trades size for
   granularity: the same data was 5.03 MB with the default writer, 5.16 MB
   at `G = 8192` (+2.5%) and 6.10 MB at `G = 1024` (+21%); the Parquet
   reader may coalesce its 1024-row batches into larger groups. A part is
   its own table because the checkpoint promotes keys per part: a key can be
   a typed column in one part, residual in another, or a different Arrow
   type in a third, and `carries` is therefore answered per (part, key),
   never globally. Each group records its id range and row count; a node
   id locates its part (ids are strictly ascending inside a part; where
   legacy parts overlap, the later row wins, as restore does today), then
   its row group, then its row by binary search of the group's ids. There
   is no dense `row == node id` layout. Zone maps are Vortex's own: min,
   max and null count by default (`bounded` min/max for strings); the row
   count is the chunk length; `sum` is not stored by default and is added
   through the writer's aggregate list only if the plan's measurements
   justify it. Engine metadata is limited to the id range and present
   count.

2. **Loader: parts straight into row-group chunks.** A new `GraphImport`
   hook hands the part's decoded Arrow column batches (not `Node` rows) to
   a store loader that converts each batch with `from_arrow_record_batch`
   and writes compressed chunks with the default strategy. The live graph
   installs the node skeleton (id, labels) and the residual-only
   properties; promoted properties never pass through `Node`,
   `PropertyMap` or `CompactProps` on restore. The reader, spans and load
   pool are the existing parquet-wide ones. A store without a parquet-wide
   checkpoint (memory, JSON, legacy) builds from the graph as today
   through the same chunk writer.

3. **One column source, consumed by the existing operators' own
   primitives — not more store arms.** The executor has no physical plan:
   operators are chosen at run time by ladders, and every operator reads
   properties through two primitives, the batched property read
   (`node_prop_batch`) and the batch filter (`PreparedBytecode::eval_batch`),
   with `Chunk` (typed `Column`s with null bitmaps and min/max zones) as the
   columnar batch. The store plugs in at those primitives, once per
   statement, through one **column source** carried by `ExecGraph` (the
   per-statement resolution `resolved_store` already performs). The source
   answers, per row group: its id range, a decoded typed column for a
   key (`Column`-shaped: typed buffer + null bitmap), and the group's zone
   (min, max, null count) taken from the Vortex statistics. When a source is
   attached the same operators run their columnar variants:
   - **Batched property read.** `node_prop_batch(ids, key, out)` takes at
     most one morsel (1024 ids) and overwrites `out[..len]` (`None` =
     absent). A scan passes ascending ids, but a fetch after an expand
     passes unsorted ids with duplicates, and the aggregate sink's
     single-node late materialization passes distinct unsorted ids in
     1024-id chunks. The variant groups the ids by row group, decodes each
     touched (group, key) once into a typed column, and scatters the values
     back to each id's original position in `out`; no whole column is ever
     decoded, and decoded groups live in a byte-bounded cache charged to the
     memory counter (point 9). A point read is the batch of one. Late
     materialization stays: the sink still reads properties only for the
     nodes that survive, and the columnar partials apply where it folds a
     whole column group.
   - **Scan.** The chunk constructor (`scan_chunk`) builds its columns
     straight from the decoded group columns instead of one property read
     per node per key; the zone comes from the stats instead of a fold over
     the buffer.
   - **Filter.** `eval_batch` runs the existing `NodeBytecode` over the
     decoded group columns; before decoding anything it asks the source for
     the zones of the program's keys and skips the group when a zone-level
     abstract evaluation of the *same bytecode* proves no row can match
     (the generalization of the batch chain's `zone_proves_no_match` from a
     single comparison to the flat program: comparisons, `IN`, `AND`, `OR`,
     `NOT`; anything else cannot prove emptiness and does not skip).
   - **Aggregate.** The aggregate sink folds a decoded typed column group by
     group (`count`, `min`, `max`, `sum`, group counts from dictionary
     codes) into the accumulators it already has, instead of one `Value`
     per row; a group the predicate covers entirely on the same column with
     no label or other per-row filter is folded from its zone without being
     decoded. Partials stream into the sink's charged state group by group
     ([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)); no
     `Vec` of all rows exists. Aggregates over a key decline to the
     decoded path unless the key is uniformly promoted across the covered
     parts, or fold the residual values in.

   No bespoke rung is added: the ladders, the operators and `NodeBytecode`
   stay; the variants change where their columns come from and let them skip
   groups. The `PropStore` equality, fold, grouped-count and filter-range
   arms (and the dead masked-fold wrappers) are deleted as the variants land;
   equality seeks run through the existing lazy postings, whose builds
   stream the source's columns, and the store's sorted side-file is retired.

4. **Pruning is one zone-level evaluation of the existing program.** The
   zone check is an abstract interpretation of the flat bytecode over
   `(min, max, null_present)` per key — "may-be-true" three-valued logic
   over the same ops the evaluator runs, so inline versus clause `WHERE`,
   `OR`/`NOT`, mirrored comparisons, two-property predicates and `$param`
   versus literal land on the same pruning by construction. It ships with
   the perturbation matrix and a measured cliff test. A key with no zone
   (residual, mixed type, or no source) is "unknown", never a skip.

5. **Reads of other kinds stay on their operators.** Expand, `ExpandInto`,
   hash joins and the morsel pipeline move ids, not properties, and are
   unchanged; they reach properties only through the batched read above.

6. **Writes, the delta and checkpoints.** Base chunks are immutable;
   writes and deletes in the overlay shadow the base tier for a statement
   (the per-snapshot serving check the store already answers decides
   whether the source applies at `ts`). A
   write copy-on-writes the node's full property row into the live tier
   (the compact record then shadows the base row); the delta publication
   feed and `ts` resolution stay. The delta is bounded by a **seal step**
   that folds committed delta rows into rewritten base chunks at
   checkpoint time (ADR-0665's rung 3, scheduled here, not deferred): once
   the promoted properties leave the compact records, the delta is the
   only in-memory home of a post-open write, so an unsealed delta is an
   unbounded-memory path. A checkpoint rewrites only dirty parts (the
   existing coalescing planner) and copies untouched parts forward; a
   part's chunks are rebuilt from the part's own file, never from the
   graph.

7. **Residual keys stay in the compact record.** Unpromoted keys (lists,
   maps, temporals, mixed types, keys beyond the 32-column cap) remain
   `CompactProps` entries. A node read merges the store's promoted
   columns with the residual. Promoting more types (Boolean, Float64 are
   already promoted by the checkpoint and become store columns here) and
   typed temporal columns are follow-ups, not part of this decision.

8. **Replacement order: double-write, migrate every reader, then drop.**
   The loader first fills the store *and* the compact records (store-on
   and store-off then return identical answers). Each reader of
   `LiveNode.props` — materialization and export, the checkpoint writer,
   index and statistics builds, constraint keys, vector matrices, the
   mutation and overlay reads, memory accounting, runtime index rechecks —
   moves, family by family, to the column source's view that merges the
   store's promoted columns with the residual (the operators' primitives
   above first; then the builders — index and statistics builds stream
   the source's columns by row group — then export, the checkpoint writer,
   mutation and the overlay). Only when the last reader
   has moved does restore stop installing promoted properties in the
   compact records. A first slice proves the premise on one hot promoted
   key end to end (every reader, the restore bypass, memory and open-time
   measured against the store off) before the loader generalizes. After
   the drop a store decode failure is a hard error: there is no compact
   record left to fall back to, and a silent fall-through would turn
   every read of that key into "absent".

9. **Memory is accounted and gated.** The store's retained compressed
   chunks and its bounded decode cache are charged to the ADR-0042
   counter *and* counted by `structure_bytes()`, the oracle that
   `recompute_used` rebuilds the counter from — a charge outside it is
   erased by the next index rebuild, version GC or redo apply (a test
   asserts that `recompute_used` after attach equals the charged value).
   Gate for leaving the preview: with the promoted properties dropped from
   the compact records, peak resident memory with the store on, reopened
   from a parquet-wide checkpoint on the baseline loadtest shapes
   ([ADR-0070](./0070-docker-baseline-loadtest-environment.md)) and LDBC SF0.1, including
   a write phase followed by a seal, is no higher than with it off, and no
   query-latency band regresses beyond
   [ADR-0245](./0245-query-latency-baseline-environment-and-gate.md)'s,
   point-heavy reads included. Parity is reachable only after the drop in
   point 8; earlier steps are measured against it, not gated by it.

## Alternatives considered

- **Keep the add-on (second copy built from the graph).** Rejected: it
  raises memory, ignores the checkpoint, and cannot replace the compact
  records.
- **Compute zone statistics in the engine only.** Rejected: Vortex writes
  and prunes with them natively; a second statistics store would be
  parallel state. Engine metadata is limited to what Vortex lacks.
- **Adopt a Parquet reader built on Vortex layouts (`vortex-parquet`).**
  Not now: it is two weeks old, its README states LLMs wrote it and no
  human reviewed it, and it reads arbitrary Parquet, not the id-window
  shape with the engine's promotion rules. Revisit when it is reviewed
  and versioned; the loader's hook takes Arrow batches either way.
- **Dense `row == node id` layout.** Rejected: the checkpoint allows id
  gaps, and the layout refused sparse id spaces or charged O(id space).
- **Whole-column decode cache.** Rejected: it keeps a decoded column
  resident per touched key, which doubles property memory
  ([ADR-0665](./0665-vortex-columnar-property-store.md) deferred it for
  that reason and the shipped store took it anyway).
- **More arms on the `PropStore` seam** (equality, folds, grouped counts,
  filter-range, masked variants, one per query shape). Rejected: each arm
  is a bespoke rung that re-implements a predicate or aggregate for the
  store; the shipped store accumulated five, three of them reachable only
  behind declared-index ordering rules. They are deleted as the column
  source lands.
- **A separate set of storage-specific physical operators** (a Vortex scan,
  a Vortex aggregate beside the existing ones). Rejected: the executor
  has no physical-plan layer to switch them in, and a parallel operator set
  duplicates predicate and aggregate semantics. The variants here are the
  same operators with a different column origin.

Fast-path gate answers. (a) The existing operators can express every query
class involved; nothing new is proposed. (b) The change subsumes the
`PropStore` arms listed above and the per-row property reads in the scan
chunk constructor, the batched read and the aggregate sink; it adds no
rung. (c) Predicates stay `NodeBytecode`; the zone check interprets the
same program. (d) Perturbation and cliff invariants (inline versus clause
`WHERE`, `OR`/`NOT`, mirrored, two-property, `$param` versus literal,
reversed direction) are asserted in `PROFILE` plan-shape tests on both the
store-on and store-off paths.

## Consequences

- Restore of a parquet-wide store builds the base tier without
  materializing property rows; open time and peak memory should fall for
  promoted-column stores. Measured, not assumed — the first gates
  are the load-memory and open-time A/B.
- The `GraphImport` surface gains a column-batch hook and the executor
  gains a property-read trait that the twenty direct readers migrate to;
  both are engine-internal.
- `relate-storage` takes the Arrow bridge (`vortex-arrow`, arrow 60) with
  the `vortex-store` feature, and the Parquet reader's Arrow version must
  agree. This is a dependency decision under the heavy-dependency rule
  and is limited to the feature-gated build.
- ADR-0665's `PropStore` dispatch ordering, delta overlay and opt-in gate
  stay; its whole-column cache and `from_graph` builder are retired for
  parquet-wide stores.
- While the store is opt-in the loader has two paths (store off: compact
  records only; store on: both, then the store alone after the drop); every
  restore, index, mutation and checkpoint test runs store-on and store-off.
- Open: decoded bytes per gather inside a row group (a point read decodes
  up to `G` rows for one value; if that misses the point-read latency
  band, the per-statement `(id, key)` memo ADR-0665 names is the
  fallback); whether `sum` earns a zone-map column; the ordering of the
  reader migrations after the first slice.
- The experimental Vortex snapshot codec and its lab crate were removed:
  the store is experimental, and this base tier replaced them.
