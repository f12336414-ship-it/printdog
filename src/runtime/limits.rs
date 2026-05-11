use crate::config::LimitsConfig;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// Global concurrency caps shared across sources and workers.
///
/// `LimitGuards` is the **single point** all modules acquire permits from.
/// Adding a new source or worker means: take the appropriate `Arc<Semaphore>`
/// here, do not introduce a parallel counter elsewhere.
#[derive(Clone)]
pub struct LimitGuards {
    /// Cap on concurrent inbound upload streams (REST + IPP + pipe).
    pub inflight_uploads: Arc<Semaphore>,
    /// Cap on concurrent v4 driver pipe connections being accepted.
    pub pipe_accepts: Arc<Semaphore>,
    /// Reserved for V4 P3 worker rate limiting; kept here so that limit
    /// caps stay in one struct from day one.
    #[allow(dead_code)]
    pub jobs_concurrent: Arc<Semaphore>,
}

impl LimitGuards {
    pub fn from_config(config: &LimitsConfig) -> Self {
        Self {
            inflight_uploads: Arc::new(Semaphore::new(config.max_inflight_uploads.max(1))),
            pipe_accepts: Arc::new(Semaphore::new(config.max_concurrent_pipe_accepts.max(1))),
            jobs_concurrent: Arc::new(Semaphore::new(config.max_concurrent_jobs.max(1))),
        }
    }

    #[allow(dead_code)]
    pub fn snapshot(&self) -> LimitGuardsSnapshot {
        LimitGuardsSnapshot {
            inflight_uploads_available: self.inflight_uploads.available_permits(),
            pipe_accepts_available: self.pipe_accepts.available_permits(),
            jobs_concurrent_available: self.jobs_concurrent.available_permits(),
        }
    }
}

/// Reserved for the future `/metrics` endpoint and watchdog (see V4_DRIVER_PLAN P3).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub struct LimitGuardsSnapshot {
    pub inflight_uploads_available: usize,
    pub pipe_accepts_available: usize,
    pub jobs_concurrent_available: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(uploads: usize, pipes: usize, jobs: usize) -> LimitsConfig {
        LimitsConfig {
            max_inflight_uploads: uploads,
            max_concurrent_pipe_accepts: pipes,
            max_concurrent_jobs: jobs,
            process_output_capture_bytes: 8192,
        }
    }

    #[test]
    fn from_config_uses_supplied_caps() {
        let guards = LimitGuards::from_config(&cfg(4, 2, 8));
        let snapshot = guards.snapshot();
        assert_eq!(snapshot.inflight_uploads_available, 4);
        assert_eq!(snapshot.pipe_accepts_available, 2);
        assert_eq!(snapshot.jobs_concurrent_available, 8);
    }

    #[test]
    fn zero_cap_is_clamped_to_at_least_one() {
        let guards = LimitGuards::from_config(&cfg(0, 0, 0));
        let snapshot = guards.snapshot();
        assert_eq!(snapshot.inflight_uploads_available, 1);
        assert_eq!(snapshot.pipe_accepts_available, 1);
        assert_eq!(snapshot.jobs_concurrent_available, 1);
    }

    #[tokio::test]
    async fn permit_is_returned_on_drop() {
        let guards = LimitGuards::from_config(&cfg(1, 1, 1));
        {
            let _permit = guards
                .inflight_uploads
                .clone()
                .acquire_owned()
                .await
                .unwrap();
            assert_eq!(guards.inflight_uploads.available_permits(), 0);
        }
        assert_eq!(guards.inflight_uploads.available_permits(), 1);
    }
}
