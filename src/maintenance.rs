use crate::config::Config;
use crate::db::Db;
use crate::storage;
use crate::webhook;
use anyhow::Result;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

pub fn spawn(db: Db, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            // Catch panics so the maintenance loop survives a poisoned database
            // mutex or other unexpected unwind. Without this, a single panic
            // in cleanup_once silently ends the task and periodic cleanup
            // stops running — the same failure mode we fixed in the pipe
            // acceptor.
            let result = AssertUnwindSafe(cleanup_once(db.clone(), config.clone()))
                .catch_unwind()
                .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "maintenance cleanup failed"),
                Err(_) => tracing::error!("maintenance cleanup panicked; restarting loop"),
            }
            sleep(Duration::from_secs(
                config.maintenance.cleanup_interval_secs.max(60),
            ))
            .await;
        }
    })
}

/// Periodically requeue jobs stuck in non-terminal in-flight states
/// (processing / dispatching / printing). Why a dedicated loop instead of
/// folding this into `cleanup_once`: file-pruning cleanup is intentionally
/// infrequent (`cleanup_interval_secs`, default 1h), but a job orphaned by a
/// panicked worker task should be requeued shortly after it goes stale — not
/// up to an hour later. Tie the cadence to `processing_timeout_secs` (the
/// staleness threshold itself) so worst-case recovery latency stays ~2x the
/// timeout regardless of how the cleanup interval is configured.
///
/// `recover_stale_jobs` also runs once at startup (main.rs serve()); this loop
/// sleeps first so it doesn't duplicate that immediate pass.
pub fn spawn_stale_recovery(db: Db, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let interval = Duration::from_secs(config.worker.processing_timeout_secs.max(60) as u64);
        loop {
            sleep(interval).await;
            let processing_timeout = config.worker.processing_timeout_secs;
            let result =
                AssertUnwindSafe(db.blocking(move |db| db.recover_stale_jobs(processing_timeout)))
                    .catch_unwind()
                    .await;
            match result {
                Ok(Ok(recovery)) if recovery.recovered > 0 => {
                    let needs_attention_count = recovery.needs_attention.len();
                    tracing::info!(
                        recovered = recovery.recovered,
                        needs_attention = needs_attention_count,
                        "recovered stale in-flight jobs"
                    );
                    for job in recovery.needs_attention {
                        if let Err(err) = webhook::enqueue_needs_attention_delivery(
                            db.clone(),
                            config.clone(),
                            job.clone(),
                        )
                        .await
                        {
                            tracing::warn!(
                                job_id = %job.id,
                                error = %err,
                                "failed to enqueue needs_attention webhook"
                            );
                        }
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "stale job recovery failed"),
                Err(_) => tracing::error!("stale job recovery panicked; restarting loop"),
            }
        }
    })
}

async fn cleanup_once(db: Db, config: Arc<Config>) -> Result<()> {
    let cutoff = Utc::now() - ChronoDuration::days(config.maintenance.retention_days.max(1));
    let batch_size = config.maintenance.cleanup_batch_size;
    let jobs = db
        .blocking(move |db| db.terminal_jobs_older_than(cutoff, batch_size))
        .await?;

    for job in jobs {
        if let Err(err) = storage::remove_job_dir_if_exists(&config.storage_path(), &job.id).await {
            tracing::warn!(job_id = %job.id, error = %err, "failed to remove retained terminal job files");
            continue;
        }
        let job_id = job.id.clone();
        if let Err(err) = db.blocking(move |db| db.delete_job(&job_id)).await {
            tracing::warn!(job_id = %job.id, error = %err, "failed to delete retained terminal job row");
            continue;
        }
        tracing::info!(job_id = %job.id, "removed retained terminal job");
    }

    let needs_attention_cutoff =
        Utc::now() - ChronoDuration::days(config.maintenance.needs_attention_retention_days.max(1));
    let needs_attention_jobs = db
        .blocking(move |db| db.needs_attention_jobs_older_than(needs_attention_cutoff, batch_size))
        .await?;

    for job in needs_attention_jobs {
        if let Err(err) = storage::remove_job_dir_if_exists(&config.storage_path(), &job.id).await {
            tracing::warn!(job_id = %job.id, error = %err, "failed to remove retained needs_attention job files");
            continue;
        }
        let job_id = job.id.clone();
        if let Err(err) = db.blocking(move |db| db.delete_job(&job_id)).await {
            tracing::warn!(job_id = %job.id, error = %err, "failed to delete retained needs_attention job row");
            continue;
        }
        tracing::info!(job_id = %job.id, "removed retained needs_attention job");
    }

    let removed_tmp =
        storage::remove_stale_tmp_uploads(&config.storage_path(), Duration::from_secs(24 * 3600))
            .await?;
    if removed_tmp > 0 {
        tracing::info!(removed_tmp, "removed stale temporary uploads");
    }

    // Capture mode leaves `.printdog-*.tmp` half-writes in the business
    // directory only when a write crashes mid-stream. Sweep stale ones (never
    // the finished `*.pdf` outputs). No-op when capture mode is off.
    if let Some(pdf_dir) = config.capture_pdf_dir() {
        let removed_capture_tmp = storage::remove_stale_capture_tmp(
            std::path::Path::new(pdf_dir),
            Duration::from_secs(24 * 3600),
        )
        .await?;
        if removed_capture_tmp > 0 {
            tracing::info!(removed_capture_tmp, "removed stale capture temp files");
        }
    }

    Ok(())
}
