//! Vortex in-memory columnar property-store experiment (ADR-0665).
//!
//! The round-1 measurement kernels (`bench`, `store`, `colstore`, `seam`,
//! `ops`) and the codec roundtrip tests. ADR-0665's graph-built store —
//! and with it this crate's engine attach/A-B glue — is retired by
//! ADR-0734; the store-on/store-off A/B is `scripts/vortex-ab.sh`. This
//! crate is never a shipped surface.
//!
//! The binary is `relate-vortex-lab` (the kernel suite).

pub mod bench;
pub mod colstore;
pub mod ops;
pub mod seam;
pub mod store;

// No `#[global_allocator]` here: a library never chooses the process's
// allocator (relate-query-latency's alloc.rs design — only the measuring
// binaries install the counting allocator). The kernels binary (`main`)
// declares it itself; a binary linking this crate for its types alone keeps
// the standard allocator and pays no per-allocation atomic.
