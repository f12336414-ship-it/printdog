use crate::config::Config;
use crate::db::Db;
use crate::models::{Job, WebhookDeliveryRecord, WebhookOutboxItem};
use anyhow::{Context, Result};
use chrono::{Duration as ChronoDuration, Utc};
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

pub async fn enqueue_terminal_delivery(db: Db, config: Arc<Config>, job: Job) -> Result<()> {
    if !job.status.is_terminal() {
        return Ok(());
    }

    let Some(url) = job
        .webhook_url
        .clone()
        .or_else(|| config.webhook.url.clone())
    else {
        return Ok(());
    };

    let event = job.status.as_str().to_string();
    let payload = WebhookPayload {
        event: event.clone(),
        job: job.clone(),
    };
    let payload_json = serde_json::to_string(&payload)?;
    let job_id = job.id.clone();
    let max_attempts = config.webhook.max_attempts.max(1);

    db.blocking(move |db| {
        db.enqueue_webhook_outbox(&job_id, &event, &url, &payload_json, max_attempts)
    })
    .await
}

pub fn spawn_outbox_worker(db: Db, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if let Err(err) = deliver_due(db.clone(), config.clone()).await {
                tracing::warn!(error = %err, "webhook outbox tick failed");
            }
            sleep(Duration::from_millis(
                config.webhook.poll_interval_ms.max(250),
            ))
            .await;
        }
    })
}

async fn deliver_due(db: Db, config: Arc<Config>) -> Result<()> {
    let batch_size = config.webhook.batch_size;
    let items = db
        .blocking(move |db| db.due_webhook_outbox(batch_size))
        .await?;
    if items.is_empty() {
        return Ok(());
    }

    let client = Client::builder()
        .timeout(Duration::from_secs(config.webhook.timeout_secs.max(1)))
        .build()
        .context("failed to build webhook client")?;

    for item in items {
        if let Err(err) = deliver_item(&client, db.clone(), item).await {
            tracing::warn!(error = %err, "webhook delivery item failed");
        }
    }

    Ok(())
}

async fn deliver_item(client: &Client, db: Db, item: WebhookOutboxItem) -> Result<()> {
    let attempt = item.attempts + 1;
    let result = client
        .post(&item.url)
        .header(CONTENT_TYPE, "application/json")
        .body(item.payload_json.clone())
        .send()
        .await;

    match result {
        Ok(response) => {
            let status = response.status();
            let body = truncate(response.text().await.unwrap_or_default(), 4096);
            let success = status.is_success();
            let status_code = status.as_u16() as i64;

            let delivery = WebhookDeliveryRecord {
                job_id: item.job_id.clone(),
                event: item.event.clone(),
                url: item.url.clone(),
                attempt,
                status_code: Some(status_code),
                response_body: Some(body),
                error: None,
            };
            db.blocking(move |db| db.record_webhook_delivery(delivery))
                .await?;

            if success {
                db.blocking(move |db| db.mark_webhook_outbox_delivered(item.id))
                    .await?;
            } else {
                schedule_retry_or_fail(
                    db,
                    item,
                    attempt,
                    format!("webhook returned status {status_code}"),
                )
                .await?;
            }
        }
        Err(err) => {
            let error = err.to_string();
            let delivery = WebhookDeliveryRecord {
                job_id: item.job_id.clone(),
                event: item.event.clone(),
                url: item.url.clone(),
                attempt,
                status_code: None,
                response_body: None,
                error: Some(error.clone()),
            };
            db.blocking(move |db| db.record_webhook_delivery(delivery))
                .await?;
            schedule_retry_or_fail(db, item, attempt, error).await?;
        }
    }

    Ok(())
}

async fn schedule_retry_or_fail(
    db: Db,
    item: WebhookOutboxItem,
    attempt: i64,
    error: String,
) -> Result<()> {
    if attempt >= item.max_attempts {
        db.blocking(move |db| db.mark_webhook_outbox_failed(item.id, attempt, &error))
            .await?;
        return Ok(());
    }

    let next_attempt_at = Utc::now() + ChronoDuration::seconds(backoff_secs(attempt));
    db.blocking(move |db| db.mark_webhook_outbox_retry(item.id, attempt, next_attempt_at, &error))
        .await
}

#[derive(Debug, Serialize)]
struct WebhookPayload {
    event: String,
    job: Job,
}

fn backoff_secs(attempt: i64) -> i64 {
    2_i64.pow(attempt.clamp(1, 6) as u32)
}

fn truncate(value: String, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value;
    }
    value.chars().take(max_chars).collect()
}
