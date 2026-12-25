### Fixed

- `execute`, `classify` and `executeScript` in `@relate/relate-wasm` check `query`, `script` and `paramsJson` for lone surrogates with one `String.prototype.isWellFormed` call instead of one host call per UTF-16 code unit. A large parameter no longer pays about 7 ms per million characters before the statement runs; engines without `isWellFormed` keep the previous check. The refusal and its message are unchanged.
