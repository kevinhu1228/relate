### Added

- The WASM bundle ships `parseEnvelope` (`@relate/relate-wasm/envelope.js`):
  it parses an envelope's text without rounding 64-bit integers — an integer
  beyond ±(2^53 − 1) comes back as a `bigint`, small integers and floats stay
  `number`, as in the JavaScript client. `JSON.parse` on the same text
  still rounds.
