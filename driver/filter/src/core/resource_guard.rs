//! Per-job resource accounting + hard caps.
//!
//! Filter is loaded into `PrintFilterPipelineSvc.exe` — if it OOMs, the
//! spooler instance for this job dies. Architecture §1 G3 (memory caps) and
//! §2.1 (filter as risk) call out: every job MUST have hard upper bounds.
//!
//! Caps enforced:
//! - `max_pages_per_job`: blocks runaway CAD prints
//! - `max_image_decode_bytes`: blocks single-image bombs
//! - `max_filter_rss_bytes`: process-wide RSS cap (best effort, polled)
//!
//! Caps NOT enforced here:
//! - PDF size: that lives in `printdog-wire::frame::FrameLimits` and is
//!   checked by both filter (before write) and daemon (on read)

use crate::core::error::{FilterError, FilterResult};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Defaults. Match the daemon's `[limits]` defaults so a filter abort
/// triggers in roughly the same regime as the daemon would have rejected.
pub const DEFAULT_MAX_PAGES_PER_JOB: u32 = 5_000;
pub const DEFAULT_MAX_IMAGE_DECODE_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_FILTER_RSS_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct ResourceLimits {
    pub max_pages_per_job: u32,
    pub max_image_decode_bytes: u64,
    pub max_filter_rss_bytes: u64,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_pages_per_job: DEFAULT_MAX_PAGES_PER_JOB,
            max_image_decode_bytes: DEFAULT_MAX_IMAGE_DECODE_BYTES,
            max_filter_rss_bytes: DEFAULT_MAX_FILTER_RSS_BYTES,
        }
    }
}

/// Per-job accountant. Drop is fine to ignore — counters reset on the next
/// guard. The struct is NOT shared across threads; each filter instance owns
/// one.
pub struct ResourceGuard {
    limits: ResourceLimits,
    pages_seen: AtomicU64,
    image_bytes_seen: AtomicU64,
    rss_check_counter: AtomicUsize,
}

impl ResourceGuard {
    pub fn new(limits: ResourceLimits) -> Self {
        Self {
            limits,
            pages_seen: AtomicU64::new(0),
            image_bytes_seen: AtomicU64::new(0),
            rss_check_counter: AtomicUsize::new(0),
        }
    }

    /// Account one page. Call once per `IXpsOMPage` consumed.
    pub fn account_page(&self) -> FilterResult<()> {
        let n = self.pages_seen.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.limits.max_pages_per_job as u64 {
            return Err(FilterError::ResourceExceeded(format!(
                "page count {n} exceeds cap {}",
                self.limits.max_pages_per_job
            )));
        }
        Ok(())
    }

    /// Account decoded image bytes. Call before allocating the buffer.
    pub fn account_image_bytes(&self, bytes: u64) -> FilterResult<()> {
        let total = self.image_bytes_seen.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if bytes > self.limits.max_image_decode_bytes {
            return Err(FilterError::ResourceExceeded(format!(
                "single image {bytes} bytes exceeds cap {}",
                self.limits.max_image_decode_bytes
            )));
        }
        let _ = total;
        Ok(())
    }

    /// Poll process RSS (every Nth call to keep cost down). Returns Err if
    /// the cap is exceeded so the caller can abort.
    pub fn check_rss_periodic(&self) -> FilterResult<()> {
        // Cheap throttle: only check every 16th call (~once per page in
        // typical XPS streaming).
        let prev = self.rss_check_counter.fetch_add(1, Ordering::Relaxed);
        if prev % 16 != 0 {
            return Ok(());
        }

        #[cfg(windows)]
        {
            let rss = current_process_rss_bytes()?;
            if rss > self.limits.max_filter_rss_bytes {
                return Err(FilterError::ResourceExceeded(format!(
                    "process RSS {rss} bytes exceeds cap {}",
                    self.limits.max_filter_rss_bytes
                )));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
fn current_process_rss_bytes() -> FilterResult<u64> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    // SAFETY: GetProcessMemoryInfo writes `size` bytes into `counters`. The
    // process handle from GetCurrentProcess is a pseudo-handle that does not
    // need to be closed.
    unsafe {
        GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size)
            .map_err(FilterError::from)?;
    }
    Ok(counters.WorkingSetSize as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(pages: u32, img_bytes: u64) -> ResourceLimits {
        ResourceLimits {
            max_pages_per_job: pages,
            max_image_decode_bytes: img_bytes,
            max_filter_rss_bytes: u64::MAX,
        }
    }

    #[test]
    fn page_cap_triggers_after_n_pages() {
        let g = ResourceGuard::new(limits(3, u64::MAX));
        assert!(g.account_page().is_ok());
        assert!(g.account_page().is_ok());
        assert!(g.account_page().is_ok());
        assert!(matches!(
            g.account_page(),
            Err(FilterError::ResourceExceeded(_))
        ));
    }

    #[test]
    fn single_image_over_cap_rejected() {
        let g = ResourceGuard::new(limits(u32::MAX, 1024));
        assert!(matches!(
            g.account_image_bytes(2048),
            Err(FilterError::ResourceExceeded(_))
        ));
    }

    #[test]
    fn small_images_are_allowed() {
        let g = ResourceGuard::new(limits(u32::MAX, 1024));
        assert!(g.account_image_bytes(100).is_ok());
        assert!(g.account_image_bytes(200).is_ok());
        assert!(g.account_image_bytes(500).is_ok());
    }
}
