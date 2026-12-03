# Python client: relate-db

## Install

```bash
pip install relate-db            # import relate
pip install 'relate-db[arrow]'   # + cursor.to_arrow()
pip install 'relate-db[pandas]'  # + cursor.to_df()
```

Python 3.9+; a PyO3 extension embedding the engine in-process — it does
not wrap the C ABI and needs no native library on a path. For an
unreleased version, build from a checkout with `make install-python`.

## Minimal usage

```python
import relate

conn = relate.connect(":memory:")     # or "./mydata" / "./task.rl"
cur = conn.execute("CREATE (p:Person {name: $name}) RETURN p", {"name": "Ada"})
p = cur.single()["p"]                    # a relate.Node
p.element_id                             # '4:rl-id:n0' == elementId(p)
cur.consume().bookmark                   # 'relate:1' — auto-commit write

conn.autocommit = False                  # explicit transaction
conn.execute("CREATE (:Person {name: 'Bob'})")
conn.commit()                            # 'relate:2' — its bookmark
conn.close()
```

Rows are `Record` dicts; `row.data()` converts nodes, relationships and paths
to plain dicts/lists (properties only, like the Neo4j driver); `row.to_dict()`
is the lossless JSON-ready form (ids, labels, type, endpoint ids, `properties`).
The cursor adds the Neo4j driver's `single()`,
`peek()`, `fetch(n)`, `data()`, `consume()` (a `ResultSummary`: counters,
resolved namespace, query type, bookmark, timings, notifications, plan)
and `graph()`.

Each `plan` node carries `estimated_rows` and `estimate_provenance`
(`measured`, `sampled`, `statistic` or `defaulted`; ADR-0708) — a `defaulted` estimate is
the planner's guess, not a measurement.

A `plan` tree for a seek-started `MATCH` nests display-only fused children
(ADR-0622): ordinary `children` entries, never executed operators, with no
rows/time/memory of their own (the parent's totals stand). A batched
`CALL { … } IN TRANSACTIONS` nests its body's operators the same way
(REL8-2047), marked by `body_of`: they run inside the operator's batch, so
they are not executed operators either and carry no metrics of their own.

A PROFILE operator's `actual` carries a `memo` dict — `probes`, `hits`,
`inserts`, `refused`, `bytes`, `disabled_count` (and `kinds` on the root) —
only when an expression memo was probed on it (ADR-0654); `bytes` is the
memo tables' allocation, never part of `memory_bytes`. A vector `SEARCH`'s
scan operator carries `vector_scan` — `{matrix, value_scan}` — saying which
path served it (`value_scan: 1` means the packed matrix declined, ADR-0705);
`expand_into` and `hash_join` appear the same way, only when that operator ran.

## Gotchas

- **Errors carry the engine's classification** — every `relate.Error`
  (and the native `RelateNativeError`) has `neo4j_code`, `gql_status`,
  `stage` (`compile`/`runtime`/`internal`) and `retryable`, from the
  engine's one source. Retry a transaction only when `e.retryable` is true
  (a write-write conflict); all four are `None` on a binding-level misuse
  (closed connection, wrong thread).
- **Durations are `relate.Duration`, never `timedelta`** — months,
  days, seconds and nanoseconds as Cypher keeps them, so `PT36H !=
  P1DT12H`; `.to_timedelta()` is the explicit lossy projection. Bind
  `relate.Duration(months=1)` for a month duration.
- **Vectors are `relate.Vector`** at every depth (`.coordinate_type`,
  `.dimension`, `.values`), never a dict; build new ones in Cypher with
  `vector($list, 3, FLOAT32)`.
- **Element ids are Cypher's `elementId()`** — `4:rl-id:n<id>` /
  `5:rl-id:r<id>`; relationships add `start_node_element_id` /
  `end_node_element_id`. Integer ids stay on `.id` / `.start_node` /
  `.end_node`.
- **Thread-affine connections** (`threadsafety` 1) — use a connection only
  on the thread that opened it; others get `ProgrammingError`.
- **One writer process per database**; `read_only=True` opens are
  unlimited. `:memory:` vanishes on close.
- **Experimental Vortex store (ADR-0703)** — set
  `os.environ["RELATE_PREVIEW"] = "vortex-store"` before the **first**
  open: the variable is process-global, so every `relate.connect` /
  `relate.Database` in the process attaches the store. The per-open
  alternative is the `preview=` keyword (ADR-0719) —
  `relate.Database(path, preview="vortex-store")` — the same grammar,
  unioned at that one open with the variable and the store's
  `relate.yaml` `preview:` list; it survives `reset()`. Needs a build
  with the `vortex-store` feature enabled (a default build fails the
  open closed naming the feature). Answers, the dialect and the
  checkpoint format are unchanged.
- **Dicts are always maps** — pass `relate.Point(srid, x, y)` for a
  point; a missing `$param` fails the statement, never binds `null`.
- **Library skill in the wheel** — `relate/.agents/skills/relate/SKILL.md`
  ships in the package; `uvx library-skills` links it for agents.

Full contract: `docs/api/python/spec.md` (parameters, returned values,
error classification, bookmarks, threading).
- **Statement timeout (ADR-0692):** `conn.statement_timeout = seconds` bounds each statement on the connection (`None`/`0` clears; the default is none). A statement past it raises `OperationalError` (`query timed out after …`); the connection stays usable.
- **Memory charge (ADR-0042):** `conn.memory_usage()` returns `relate.MemoryUsage(used, limit)` — the logical graph+index bytes the `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` cap is enforced on (a vector is `16 + 2|4|8·dim`), not RSS; `limit` is `None` when unlimited.
