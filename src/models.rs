use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Received,
    Stored,
    Queued,
    Processing,
    Dispatching,
    Printing,
    Completed,
    Failed,
    Canceled,
    NeedsAttention,
}

impl JobStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Stored => "stored",
            Self::Queued => "queued",
            Self::Processing => "processing",
            Self::Dispatching => "dispatching",
            Self::Printing => "printing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::NeedsAttention => "needs_attention",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobStatus {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "received" => Ok(Self::Received),
            "stored" => Ok(Self::Stored),
            "queued" => Ok(Self::Queued),
            "processing" => Ok(Self::Processing),
            "dispatching" => Ok(Self::Dispatching),
            "printing" => Ok(Self::Printing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "canceled" | "cancelled" => Ok(Self::Canceled),
            "needs_attention" => Ok(Self::NeedsAttention),
            other => Err(anyhow!("unknown job status: {other}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: Option<String>,
    pub printer: String,
    pub status: JobStatus,
    pub original_filename: Option<String>,
    pub file_path: String,
    pub metadata_path: String,
    pub content_type: Option<String>,
    pub size_bytes: i64,
    pub idempotency_key: Option<String>,
    pub webhook_url: Option<String>,
    pub attempts: i64,
    pub max_attempts: i64,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub queued_at: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub canceled_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub id: i64,
    pub job_id: String,
    pub status: JobStatus,
    pub message: String,
    pub details_json: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Printer {
    pub name: String,
    pub driver: String,
    pub uri: Option<String>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateJobRecord {
    pub id: String,
    pub name: Option<String>,
    pub printer: String,
    pub original_filename: Option<String>,
    pub file_path: String,
    pub metadata_path: String,
    pub content_type: Option<String>,
    pub size_bytes: i64,
    pub idempotency_key: Option<String>,
    pub webhook_url: Option<String>,
    pub max_attempts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDeliveryRecord {
    pub job_id: String,
    pub event: String,
    pub url: String,
    pub attempt: i64,
    pub status_code: Option<i64>,
    pub response_body: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookOutboxItem {
    pub id: i64,
    pub job_id: String,
    pub event: String,
    pub url: String,
    pub payload_json: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_attempt_at: DateTime<Utc>,
}

pub fn now() -> DateTime<Utc> {
    Utc::now()
}

pub fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

pub fn format_time(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_documented_statuses() {
        let statuses = [
            "received",
            "stored",
            "queued",
            "processing",
            "dispatching",
            "printing",
            "completed",
            "failed",
            "canceled",
            "needs_attention",
        ];

        for status in statuses {
            assert_eq!(JobStatus::from_str(status).unwrap().to_string(), status);
        }
    }
}
