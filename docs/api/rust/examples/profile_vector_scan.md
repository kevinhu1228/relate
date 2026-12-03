# PROFILE vector-scan path example

Run with `cargo run -p relate --example profile_vector_scan`.

A vector `SEARCH` is answered by one of two paths that return identical
answers (ADR-0705): the packed `f32` matrix, or the `Value` sweep the
matrix declines to — on a view with uncommitted writes, a relationship or
multi-label index, or a vector the matrix cannot pack exactly. `PROFILE`
reports which one served: `ClauseMetrics::vector_scan` is a
`VectorScanCounters { matrix, value_scan }` counting the scans the clause
ran by serving path.

The example profiles one `SEARCH` over a committed `FLOAT32` store (one
`matrix` scan), then the same statement inside a transaction holding an
unrelated uncommitted write (one `value_scan`, the same rows). On the
machine-native wire form the group is `VectorScanMatrix` and
`VectorScanValue`, presence-only and emitted together — a zero names the
path that did not serve — and a statement with no vector scan carries
neither (pinned by `relate/relate/tests/integration/vector_profile_path.rs`).
