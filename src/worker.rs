use crate::config::Config;
use crate::db::Db;
use crate::models::{Job, JobStatus};
use crate::runtime::LimitGuards;
use crate::{perf, print, webhook};
use anyhow::{Result, anyhow};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio::time::{Duration, sleep};

/// RAII guard that releases the per-printer in-flight slot when dropped.
///
/// Why: `process_job` runs in a `tokio::spawn`-ed task. If it panics, the
/// task unwinds but never reaches an explicit `active_printers.remove()`
/// call. Without this guard the printer name stays in the HashSet forever,
/// and every subsequent job for that printer skips at the `contains()`
/// check — invisible to the operator, only fixed by a process restart.
///
/// Using `std::sync::Mutex` (not `tokio::sync::Mutex`) is deliberate: `Drop`
/// is synchronous, and the critical sections are tiny inserts/removes that
/// never `.await`. Poisoned-lock recovery falls back to `into_inner()`
/// because a panic in another holder doesn't make the HashSet unsafe.
struct PrinterSlot {
    set: Arc<Mutex<HashSet<String>>>,
    printer: String,
}

impl Drop for PrinterSlot {
    fn drop(&mut self) {
        let mut set = match self.set.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        set.remove(&self.printer);
    }
}

#[derive(Clone, Default)]
pub struct QueueSignal {
    notify: Arc<Notify>,
}

impl QueueSignal {
    pub fn new() -> Self {
        Self {
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn notify_job_available(&self) {
        self.notify.notify_one();
    }

    async fn wait(&self) {
        self.notify.notified().await;
    }
}

pub fn spawn(
    db: Db,
    config: Arc<Config>,
    limits: LimitGuards,
    queue_signal: QueueSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let active_printers = Arc::new(Mutex::new(HashSet::<String>::new()));
        loop {
            if let Err(err) = tick(
                db.clone(),
                config.clone(),
                limits.clone(),
                active_printers.clone(),
            )
            .await
            {
                tracing::error!(error = %err, "worker tick failed");
            }
            tokio::select! {
                _ = queue_signal.wait() => {}
                _ = sleep(Duration::from_millis(config.worker.poll_interval_ms.max(100))) => {}
            }
        }
    })
}

async fn tick(
    db: Db,
    config: Arc<Config>,
    limits: LimitGuards,
    active_printers: Arc<Mutex<HashSet<String>>>,
) -> Result<()> {
    let batch_size = config.worker.batch_size;
    let query_started = std::time::Instant::now();
    let jobs = db.blocking(move |db| db.queued_jobs(batch_size)).await?;
    let queued_count = jobs.len();
    if queued_count > 0 {
        tracing::info!(
            target: "printdog::perf",
            queued_count,
            db_query_ms = perf::elapsed_ms(query_started),
            "perf worker.tick"
        );
    }

    for job in jobs {
        let printer = job.printer.clone();
        let slot = {
            let mut active = match active_printers.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if active.contains(&printer) {
                continue;
            }
            active.insert(printer.clone());
            PrinterSlot {
                set: active_printers.clone(),
                printer: printer.clone(),
            }
        };

        let job_permit = limits.jobs_concurrent.clone().acquire_owned().await?;
        let db = db.clone();
        let config = config.clone();
        tokio::spawn(async move {
            // `_slot` releases the active_printers entry on Drop, including
            // the panic-unwind path. Keep the binding alive across the await.
            let _slot = slot;
            let _job_permit = job_permit;
            if let Err(err) = process_job(db.clone(), config.clone(), job).await {
                tracing::error!(error = %err, "job processing failed");
            }
        });
    }

    Ok(())
}

async fn process_job(db: Db, config: Arc<Config>, job: Job) -> Result<()> {
    let process_started = std::time::Instant::now();
    let job_id = job.id.clone();
    let Some(claimed) = db.blocking(move |db| db.claim_job(&job_id)).await? else {
        return Ok(());
    };
    let queue_wait_ms = claimed.queued_at.map(perf::since_ms).unwrap_or(0);
    tracing::info!(
        target: "printdog::perf",
        job_id = %claimed.id,
        printer = %claimed.printer,
        attempt = claimed.attempts,
        queue_wait_ms,
        since_created_ms = perf::since_ms(claimed.created_at),
        "perf worker.claim"
    );

    let claimed_id = claimed.id.clone();
    let Some(_dispatching) = db
        .blocking(move |db| db.mark_dispatching(&claimed_id))
        .await?
    else {
        finish_if_canceled(&db, &claimed.id).await?;
        return Ok(());
    };

    let claimed_id = claimed.id.clone();
    let Some(printing) = db.blocking(move |db| db.mark_printing(&claimed_id)).await? else {
        finish_if_canceled(&db, &claimed.id).await?;
        return Ok(());
    };
    if finish_if_canceled(&db, &claimed.id).await? {
        return Ok(());
    }
    let print_started = std::time::Instant::now();
    let result = tokio::select! {
        result = print::dispatch(config.clone(), &printing) => result,
        canceled = wait_until_canceled(db.clone(), claimed.id.clone()) => {
            canceled?;
            Err(anyhow!("job canceled while print command was running"))
        }
    };
    let print_dispatch_ms = perf::elapsed_ms(print_started);

    if finish_if_canceled(&db, &claimed.id).await? {
        return Ok(());
    }

    match result {
        Ok(message) => {
            tracing::info!(job_id = %claimed.id, printer = %claimed.printer, message = %message, "print job completed");
            let printed_job = printing.clone();
            let Some(completed) = db.blocking(move |db| db.complete_job(&printed_job)).await?
            else {
                if !finish_if_canceled(&db, &claimed.id).await? {
                    tracing::warn!(
                        job_id = %claimed.id,
                        printer = %claimed.printer,
                        attempt = printing.attempts,
                        "print command succeeded but job state no longer accepted completion"
                    );
                }
                return Ok(());
            };
            tracing::info!(
                target: "printdog::perf",
                job_id = %completed.id,
                printer = %completed.printer,
                status = %completed.status,
                queue_wait_ms,
                print_dispatch_ms,
                total_process_ms = perf::elapsed_ms(process_started),
                total_since_created_ms = perf::since_ms(completed.created_at),
                "perf worker.process"
            );
            webhook::enqueue_terminal_delivery(db, config, completed).await?;
        }
        Err(err) => {
            let error = err.to_string();
            tracing::warn!(job_id = %claimed.id, printer = %claimed.printer, error = %error, "print job attempt failed");
            let Some(updated) = db
                .blocking(move |db| db.fail_or_retry_job(&printing, &error))
                .await?
            else {
                finish_if_canceled(&db, &claimed.id).await?;
                return Ok(());
            };
            tracing::warn!(
                target: "printdog::perf",
                job_id = %updated.id,
                printer = %updated.printer,
                status = %updated.status,
                queue_wait_ms,
                print_dispatch_ms,
                total_process_ms = perf::elapsed_ms(process_started),
                total_since_created_ms = perf::since_ms(updated.created_at),
                "perf worker.process"
            );
            if updated.status.is_terminal() {
                webhook::enqueue_terminal_delivery(db, config, updated).await?;
            }
        }
    }

    Ok(())
}

async fn finish_if_canceled(db: &Db, job_id: &str) -> Result<bool> {
    let job_id = job_id.to_string();
    let job = db.blocking(move |db| db.get_job(&job_id)).await?;
    if job.status == JobStatus::Canceled {
        let job_id = job.id;
        db.blocking(move |db| db.cancel_current_attempt(&job_id))
            .await?;
        return Ok(true);
    }
    Ok(false)
}

async fn wait_until_canceled(db: Db, job_id: String) -> Result<()> {
    loop {
        sleep(Duration::from_millis(250)).await;
        let id = job_id.clone();
        let job = db.blocking(move |db| db.get_job(&id)).await?;
        if job.status == JobStatus::Canceled {
            return Ok(());
        }
    }
}
