### Fixed

- `isWasmTrap` in `@relate/relate-wasm` classifies the error `free()` throws on a trapped instance (`attempted to take ownership of Rust value while it was borrowed`) as a trap, so a host that frees the handle in a `catch` block can tell a dead instance from a usable one.
