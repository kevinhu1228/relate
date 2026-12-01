# Vortex A/B: store-on versus store-off memory and open time

`scripts/vortex-ab.sh` is the repeatable measurement behind
[ADR-0734](../adr/0734-vortex-row-group-property-base-tier.md) point 8:
one parquet-wide checkpoint, opened three times with the Vortex property store
off and three times with it on, reporting each arm's median peak RSS and open
time as one JSON line.

The harness builds the release `relate` CLI with the `vortex-store` and
`parquet` features once per invocation, then generates a checkpoint of
`:Item` nodes carrying one promoted key (2,000,000 nodes with one Int key by
default), reusing a cached copy when one is present. Each of the six runs is
a separate
`relate query 'RETURN 1' --read-only` process on a fresh copy of that
checkpoint. Store-on passes `--vortex-store` and
`RELATE_VORTEX_PREMISE_KEY=key`, so the promoted `key` column is served by the
column source and dropped from the compact records; store-off unsets both, so
an exported preview flag cannot leak into the baseline. Peak RSS is
`/usr/bin/time -l`'s `maximum resident set size`; the load average
(`sysctl -n vm.loadavg`) is stamped before every run.

## Running it

```
scripts/vortex-ab.sh
```

A quick size, useful while iterating:

```
scripts/vortex-ab.sh --nodes 200000
```

Run from the repository root. The first invocation compiles the vortex tree in
release mode, which takes minutes; later invocations reuse cargo's cache. The
checkpoint cache is keyed by node count and key kind, so changing either
regenerates once and then reuses.

## Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--nodes N` | `2000000` | node count of the generated checkpoint |
| `--key-kind int\|float\|string` | `int` | the promoted key's value kind; the property is always `key` |
| `-h`, `--help` | | print usage |

## Environment

| Variable | Effect |
| --- | --- |
| `TMPDIR` | root of the checkpoint cache: `$TMPDIR/relate-vortex-ab/checkpoint-<nodes>-<kind>`; per-run copies live under `$TMPDIR/vortex-ab-runs.*/` and are removed on exit |
| `CARGO_TARGET_DIR` | cargo's build output; the CLI is read from `<CARGO_TARGET_DIR>/release/relate` (default `<repo>/target`) |

## Output

One JSON line on stdout and nothing else:

```json
{"rss_off_mb":430.4,"rss_on_mb":317.4,"rss_delta_pct":-26.27,"open_off_s":1.450,"open_on_s":1.570,"open_delta_pct":8.28,"loads":[{"mode":"off","run":1,"loadavg":[31.13,75.13,109.95]},{"mode":"on","run":1,"loadavg":[29.76,74.12,109.38]},{"mode":"off","run":2,"loadavg":[29.76,74.12,109.38]},{"mode":"on","run":2,"loadavg":[29.76,74.12,109.38]},{"mode":"off","run":3,"loadavg":[28.82,73.18,108.85]},{"mode":"on","run":3,"loadavg":[28.82,73.18,108.85]}]}
```

| Key | Meaning |
| --- | --- |
| `rss_off_mb` | median peak RSS of the three store-off opens, MB (1024 × 1024 bytes) |
| `rss_on_mb` | median peak RSS of the three store-on opens, MB |
| `rss_delta_pct` | store-on relative to store-off, percent |
| `open_off_s` | median wall seconds of one store-off open process |
| `open_on_s` | median wall seconds of one store-on open process |
| `open_delta_pct` | store-on relative to store-off, percent |
| `loads` | the load average (1/5/15 min) stamped before each of the six runs, in run order: off 1, on 1, off 2, … |

## Reading it

- **Median of three**, a middle row rather than a best-of. The load stamps say
  whether the host was quiet; absolute numbers are host-class properties, so
  compare runs on the same host, not across machines.
- **Reporting, never gating** (the sqlite-gate rule): no threshold fails the
  script. It fails only on a run it cannot read back — a failed open, or a
  `time(1)` output missing its peak-RSS or real line.
- **macOS only**: `/usr/bin/time -l` is BSD time(1).
- **Open time is the whole process** — `relate query 'RETURN 1' --read-only`
  including process startup. Both arms pay that startup alike, so the delta is
  the store's.
