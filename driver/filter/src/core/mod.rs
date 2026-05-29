//! Cross-cutting helpers for the filter:
//! - `capture`: parses the `[capture]` config section and owns filter log /
//!   diagnostics output paths, exception logs, and retention pruning
//! - `error`: maps `anyhow::Error` and our own error types to `HRESULT`
//! - `panic_guard`: catches Rust panics at FFI boundaries (panic across
//!   `extern "C"` is undefined behavior)
//! - `resource_guard`: enforces page count and RSS caps so a single bad job
//!   cannot OOM the spooler

pub mod capture;
pub mod error;
pub mod panic_guard;
pub mod resource_guard;
pub mod tracing_init;
