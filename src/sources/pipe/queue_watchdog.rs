//! Windows print queue watchdog for the v4 virtual printer.
//!
//! If a printing client dies while Windows is still spooling a document, the
//! v4 filter can block inside `IPrintReadStream::ReadBytes` until the spooler
//! gives up. While that head job is stuck, Windows serializes later jobs behind
//! it and the queue appears to grow forever. This daemon-side watchdog deletes
//! only the head job after Windows reports a blocking timeout state, so
//! normal long-running spooling or printing jobs are left alone.

#![cfg(windows)]

use crate::config::Config;
use std::io;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Printing::{
    ClosePrinter, EnumJobsW, JOB_CONTROL_DELETE, JOB_INFO_1W, JOB_STATUS_DELETED,
    JOB_STATUS_DELETING, JOB_STATUS_PRINTED, OpenPrinterW, SetJobW,
};
use windows::core::{Error as WindowsError, PCWSTR};

const ENUM_JOB_LIMIT: u32 = 64;

pub fn spawn(config: std::sync::Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(supervise(config))
}

async fn supervise(config: std::sync::Arc<Config>) {
    let initial_backoff = Duration::from_millis(500);
    let max_backoff = Duration::from_secs(30);
    let mut backoff = initial_backoff;

    loop {
        match tokio::spawn(run(config.clone())).await {
            Ok(()) => {
                tracing::info!("print queue watchdog exited");
                break;
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    backoff_ms = backoff.as_millis() as u64,
                    "print queue watchdog crashed; restarting"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(max_backoff);
            }
        }
    }
}

async fn run(config: std::sync::Arc<Config>) {
    if !config.pipe.queue_watchdog_enabled {
        tracing::info!("print queue watchdog disabled by config");
        return;
    }

    let queue_name = config.pipe.windows_queue_name.trim().to_string();
    if queue_name.is_empty() {
        tracing::warn!("print queue watchdog skipped because pipe.windows_queue_name is empty");
        return;
    }

    let poll_interval = Duration::from_secs(config.pipe.queue_watchdog_poll_secs.max(1));
    let stale_timeout = Duration::from_secs(config.pipe.stale_queue_head_timeout_secs.max(1));
    tracing::info!(
        printer_name = %queue_name,
        poll_interval_ms = poll_interval.as_millis() as u64,
        stale_timeout_ms = stale_timeout.as_millis() as u64,
        "print queue watchdog starting"
    );

    let mut observed = HeadObservation::default();
    loop {
        let queue_name_for_poll = queue_name.clone();
        let poll_result =
            tokio::task::spawn_blocking(move || enumerate_jobs(&queue_name_for_poll)).await;

        match poll_result {
            Ok(Ok(jobs)) => {
                if let Some(decision) = observed.update(&jobs, stale_timeout) {
                    tracing::warn!(
                        printer_name = %queue_name,
                        job_id = decision.job_id,
                        document = %decision.document,
                        status = decision.status,
                        status_text = %decision.status_text,
                        queued_behind = decision.queued_behind,
                        observed_ms = decision.observed_for.as_millis() as u64,
                        "stale head print job detected; deleting it so later jobs can continue"
                    );
                    let queue_name_for_delete = queue_name.clone();
                    let job_id = decision.job_id;
                    match tokio::task::spawn_blocking(move || {
                        delete_job(&queue_name_for_delete, job_id)
                    })
                    .await
                    {
                        Ok(Ok(())) => {
                            tracing::warn!(
                                printer_name = %queue_name,
                                job_id,
                                "stale head print job deleted"
                            );
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(
                                printer_name = %queue_name,
                                job_id,
                                error = %err,
                                "failed to delete stale head print job"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                printer_name = %queue_name,
                                job_id,
                                error = %err,
                                "stale head print job delete task failed"
                            );
                        }
                    }
                    observed.clear_job(job_id);
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(
                    printer_name = %queue_name,
                    error = %err,
                    "print queue watchdog poll failed"
                );
                observed.clear();
            }
            Err(err) => {
                tracing::warn!(
                    printer_name = %queue_name,
                    error = %err,
                    "print queue watchdog task join failed"
                );
                observed.clear();
            }
        }

        tokio::time::sleep(poll_interval).await;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JobSnapshot {
    job_id: u32,
    position: u32,
    status: u32,
    document: String,
    status_text: String,
    total_pages: u32,
    pages_printed: u32,
}

#[derive(Debug, Clone)]
struct StaleHeadDecision {
    job_id: u32,
    document: String,
    status: u32,
    status_text: String,
    queued_behind: usize,
    observed_for: Duration,
}

#[derive(Debug)]
struct HeadProgress {
    snapshot: JobSnapshot,
    last_progress_at: Instant,
}

#[derive(Debug, Default)]
struct HeadObservation {
    head: Option<HeadProgress>,
}

impl HeadObservation {
    fn update(
        &mut self,
        jobs: &[JobSnapshot],
        stale_timeout: Duration,
    ) -> Option<StaleHeadDecision> {
        let head = jobs.first()?;
        let queued_behind = jobs.len().saturating_sub(1);

        if !is_blocking_head_status(head.status, &head.status_text, queued_behind) {
            self.clear();
            return None;
        }

        let now = Instant::now();
        let observation = match self.head.as_mut() {
            Some(observation)
                if observation.snapshot.job_id == head.job_id
                    && same_progress(&observation.snapshot, head) =>
            {
                observation
            }
            _ => {
                self.head = Some(HeadProgress {
                    snapshot: head.clone(),
                    last_progress_at: now,
                });
                return None;
            }
        };
        let observed_for = now.saturating_duration_since(observation.last_progress_at);
        if observed_for < stale_timeout {
            return None;
        }

        Some(StaleHeadDecision {
            job_id: head.job_id,
            document: head.document.clone(),
            status: head.status,
            status_text: head.status_text.clone(),
            queued_behind,
            observed_for,
        })
    }

    fn clear_job(&mut self, job_id: u32) {
        if self
            .head
            .as_ref()
            .is_some_and(|observation| observation.snapshot.job_id == job_id)
        {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.head = None;
    }
}

fn same_progress(previous: &JobSnapshot, current: &JobSnapshot) -> bool {
    previous.status == current.status
        && previous.status_text == current.status_text
        && previous.total_pages == current.total_pages
        && previous.pages_printed == current.pages_printed
}

fn is_blocking_head_status(status: u32, status_text: &str, queued_behind: usize) -> bool {
    if queued_behind == 0 {
        return false;
    }
    if status & (JOB_STATUS_DELETING | JOB_STATUS_DELETED | JOB_STATUS_PRINTED) != 0 {
        return false;
    }

    let _ = status_text;
    true
}

fn enumerate_jobs(printer_name: &str) -> io::Result<Vec<JobSnapshot>> {
    let handle = open_printer(printer_name)?;
    let mut needed = 0u32;
    let mut returned = 0u32;
    unsafe {
        let _ = EnumJobsW(
            handle.0,
            0,
            ENUM_JOB_LIMIT,
            1,
            None,
            &mut needed,
            &mut returned,
        );
    }
    if needed == 0 {
        return Ok(Vec::new());
    }

    let mut buffer = vec![0u8; needed as usize];
    unsafe {
        EnumJobsW(
            handle.0,
            0,
            ENUM_JOB_LIMIT,
            1,
            Some(&mut buffer),
            &mut needed,
            &mut returned,
        )
        .map_err(windows_to_io)?;
    }

    let mut jobs = Vec::with_capacity(returned as usize);
    let base = buffer.as_ptr() as *const JOB_INFO_1W;
    for index in 0..returned as usize {
        let info = unsafe { std::ptr::read_unaligned(base.add(index)) };
        jobs.push(JobSnapshot {
            job_id: info.JobId,
            position: info.Position,
            status: info.Status,
            document: pwstr_to_string(info.pDocument),
            status_text: pwstr_to_string(info.pStatus),
            total_pages: info.TotalPages,
            pages_printed: info.PagesPrinted,
        });
    }
    jobs.sort_by_key(|job| {
        (
            if job.position == 0 {
                u32::MAX
            } else {
                job.position
            },
            job.job_id,
        )
    });
    Ok(jobs)
}

fn delete_job(printer_name: &str, job_id: u32) -> io::Result<()> {
    let handle = open_printer(printer_name)?;
    let ok = unsafe { SetJobW(handle.0, job_id, 0, None, JOB_CONTROL_DELETE).as_bool() };
    if ok {
        Ok(())
    } else {
        Err(windows_to_io(WindowsError::from_win32()))
    }
}

fn open_printer(printer_name: &str) -> io::Result<PrinterHandle> {
    let wide: Vec<u16> = printer_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut handle = HANDLE::default();
    unsafe {
        OpenPrinterW(PCWSTR(wide.as_ptr()), &mut handle, None).map_err(windows_to_io)?;
    }
    Ok(PrinterHandle(handle))
}

fn pwstr_to_string(value: windows::core::PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    unsafe { value.to_string().unwrap_or_default().trim().to_string() }
}

fn windows_to_io(error: WindowsError) -> io::Error {
    io::Error::new(io::ErrorKind::Other, error.to_string())
}

struct PrinterHandle(HANDLE);

impl Drop for PrinterHandle {
    fn drop(&mut self) {
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(job_id: u32, status: u32, status_text: &str) -> JobSnapshot {
        JobSnapshot {
            job_id,
            position: job_id,
            status,
            document: format!("job-{job_id}"),
            status_text: status_text.to_string(),
            total_pages: 1,
            pages_printed: 0,
        }
    }

    #[test]
    fn blocking_head_requires_a_queued_job_behind_it() {
        assert!(!is_blocking_head_status(0, "打印作业超时", 0));
        assert!(is_blocking_head_status(0, "打印作业超时", 1));
    }

    #[test]
    fn deleting_or_printed_jobs_are_not_watchdog_targets() {
        assert!(!is_blocking_head_status(
            JOB_STATUS_DELETING,
            "打印作业超时",
            1
        ));
        assert!(!is_blocking_head_status(
            JOB_STATUS_PRINTED,
            "打印作业超时",
            1
        ));
    }

    #[test]
    fn active_head_with_jobs_behind_is_watched_for_no_progress() {
        assert!(is_blocking_head_status(8, "", 2));
        assert!(is_blocking_head_status(16, "", 2));
        assert!(is_blocking_head_status(8 | 16 | 4096, "", 2));
    }

    #[test]
    fn error_or_timeout_head_with_jobs_behind_is_watched() {
        assert!(is_blocking_head_status(2, "", 2));
        assert!(is_blocking_head_status(2, "Error", 2));
        assert!(is_blocking_head_status(2, "打印作业超时", 2));
    }

    #[test]
    fn head_observation_waits_for_timeout() {
        let mut observation = HeadObservation::default();
        let jobs = vec![snapshot(1, 0, "打印作业超时"), snapshot(2, 0, "")];

        assert!(observation.update(&jobs, Duration::from_secs(60)).is_none());
        observation.head.as_mut().unwrap().last_progress_at =
            Instant::now() - Duration::from_secs(61);

        let decision = observation.update(&jobs, Duration::from_secs(60)).unwrap();
        assert_eq!(decision.job_id, 1);
        assert_eq!(decision.queued_behind, 1);
    }

    #[test]
    fn head_progress_resets_stale_timer() {
        let mut observation = HeadObservation::default();
        let mut jobs = vec![snapshot(1, 16, "正在进行"), snapshot(2, 0, "")];

        assert!(observation.update(&jobs, Duration::from_secs(60)).is_none());
        observation.head.as_mut().unwrap().last_progress_at =
            Instant::now() - Duration::from_secs(61);
        jobs[0].pages_printed = 1;

        assert!(observation.update(&jobs, Duration::from_secs(60)).is_none());
        assert!(
            observation
                .head
                .as_ref()
                .unwrap()
                .last_progress_at
                .elapsed()
                < Duration::from_secs(1)
        );
    }

    #[test]
    fn null_windows_job_status_is_an_empty_string() {
        assert_eq!(pwstr_to_string(windows::core::PWSTR::null()), "");
    }
}
