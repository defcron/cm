//! cm's library crate: the actual CLI logic (`cli`), the HTTP client that
//! talks to a Mirror server (`client`), configuration resolution
//! (`config`), and on-disk conversation-thread state (`state`).
//!
//! Split out from the `cm` binary (see `src/main.rs`, which is now a thin
//! `Cli::parse()` + `cli::run()` shim) so that:
//! - Unit tests can exercise internal functions directly (`cargo test
//!   --lib`) instead of only through the compiled binary.
//! - Integration tests (`tests/`) and benchmarks (`benches/`) can link
//!   against this crate the normal Cargo way.
//! - Coverage tooling (`cargo llvm-cov`) sees one instrumented artifact
//!   whether a test calls into `cm::cli::run` in-process or spawns the
//!   compiled binary as a subprocess (see tests/cli_integration.rs).

// Excludes each crate's own `#[cfg(test)] mod tests` block from coverage
// instrumentation via #[coverage(off)] below - coverage should measure how
// much of the PRODUCTION code the tests exercise, not how much of the test
// code itself executes (a test helper's unused branch is noise, not a gap).
#![feature(coverage_attribute)]

pub mod cli;
pub mod client;
pub mod config;
pub mod state;
