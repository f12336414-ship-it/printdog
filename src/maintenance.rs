use crate::config::Config;
use crate::db::Db;
use crate::storage;
use anyhow::Result;
use chrono::{Duration as ChronoDuration, Utc};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

pub fn spawn(db: Db, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(err) = cleanup_once(db.clone(), config.clone()).await {
                tracing::warn!(error = %err, "maintenance cleanup failed");
            }
            sleep(Duration::from_secs(
                config.maintenance.cleanup_interval_secs.max(60),
            ))
            .await;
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
        storage::remove_job_dir_if_exists(&config.storage_path(), &job.id).await;
        let job_id = job.id.clone();
        db.blocking(move |db| db.delete_job(&job_id)).await?;
        tracing::info!(job_id = %job.id, "removed retained terminal job");
    }

    let removed_tmp =
        storage::remove_stale_tmp_uploads(&config.storage_path(), Duration::from_secs(24 * 3600))
            .await?;
    if removed_tmp > 0 {
        tracing::info!(removed_tmp, "removed stale temporary uploads");
    }

    Ok(())
}
