### Changed

- A map value now stores up to 16 entries in a fitted sorted vector instead
  of a `BTreeMap`, cutting the fixed memory cost of small maps: a list of
  500k one-key maps peaks near 230 MB instead of 625 MB. Rust code builds
  map values with `Value::map(..)`; `Value::Map` now holds `Arc<ValueMap>`.
