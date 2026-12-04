### Notes

- The experimental Vortex property store is now a row-group base tier (ADR-0734): a
  parquet-wide restore loads each node part's promoted node-property columns into row-group
  chunks and leaves them out of the compact records, an incremental checkpoint seals the
  write delta back into the base parts, and the zone maps prune row groups without decoding
  them. Still behind the default-off `vortex-store` feature and the `--vortex-store` /
  `RELATE_PREVIEW=vortex-store` opt-in; the ADR-0734 parity gate has not passed (reopen peak
  RSS falls about 25%, but a whole-node property read regresses past its latency band), so
  the store stays experimental.
- The experimental Vortex snapshot codec and its measurement crate are removed: the store is
  the row-group base tier over the parquet-wide checkpoint, and no Vortex checkpoint format
  remains.
