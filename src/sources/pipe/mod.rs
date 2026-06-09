//! v4 driver intake over Windows Named Pipes.
//!
//! Wire protocol (frame + ticket) lives in the shared `printdog-wire` crate
//! so the daemon and the v4 Filter compile against the same source. The
//! acceptor (Windows-only) reads frames off the pipe and forwards them to
//! `JobService`.

#[cfg(windows)]
mod acceptor;
#[cfg(windows)]
mod acl;
#[cfg(windows)]
mod process_monitor;
#[cfg(windows)]
mod queue_watchdog;

use crate::config::Config;
use crate::runtime::LimitGuards;
use crate::services::JobService;
use crate::worker::QueueSignal;
use std::sync::Arc;

/// Spawn the pipe acceptor task. Returns `None` on platforms without
/// Named Pipe support (i.e., non-Windows) and when the acceptor is
/// disabled in config.
pub fn spawn(
    config: Arc<Config>,
    jobs: JobService,
    limits: LimitGuards,
    queue_signal: QueueSignal,
) -> Option<tokio::task::JoinHandle<()>> {
    if !config.pipe.enabled {
        tracing::info!("v4 pipe intake disabled by config");
        return None;
    }
    #[cfg(windows)]
    {
        let _process_monitor = process_monitor::spawn();
        let _queue_watchdog = queue_watchdog::spawn(config.clone());
        Some(acceptor::spawn(config, jobs, limits, queue_signal))
    }
    #[cfg(not(windows))]
    {
        let _ = (config, jobs, limits, queue_signal);
        tracing::warn!(
            "v4 pipe intake is enabled in config but Named Pipes are only available on Windows; skipping"
        );
        None
    }
}
