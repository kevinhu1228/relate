### Fixed

- `parseEnvelope` in `@relate/relate-wasm` takes its exact integer path only for a result that holds an integer token of 16 or more digits. Floats such as `0.30000000000000004` and the envelope's own timing fields no longer send a result there, so those results parse at `JSON.parse` speed. The parsed values are unchanged.
