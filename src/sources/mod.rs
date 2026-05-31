//! Job ingestion sources.
//!
//! Each submodule wraps one transport (REST / local file / Windows pipe / future CUPS / ...) and
//! converts incoming traffic into a `services::PendingJobUpload`, then calls
//! `services::JobService::create_job`. **No source ever bypasses JobService.**
//! Adding a new source means adding a submodule here, not changing the worker
//! or the database layer.

pub mod pipe;
