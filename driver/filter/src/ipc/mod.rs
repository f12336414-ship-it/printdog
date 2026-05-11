//! IPC to the daemon.
//!
//! Wire encoding lives in `printdog-wire::frame` (shared with the daemon).
//! Transport (Named Pipe client) lives in `pipe_client`.

pub mod pipe_client;

// Re-export the wire types so call sites in `filter.rs` can write
// `use crate::ipc::{FrameFlags, ...}` without reaching into the wire crate
// directly. This is a thin shim — do NOT add filter-side state here.
pub use printdog_wire::frame::{FrameFlags, FrameLimits};
