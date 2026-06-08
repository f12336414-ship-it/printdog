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
    /// How this job's bytes are stored. `internal` = the daemon's own
    /// `data/files/jobs/<id>/` layout (queued + printed by the worker).
    /// `capture_pdf_dir` = written straight to `[capture].pdf_dir` as a flat
    /// PDF and marked `completed` (capture-only, no downstream print).
    #[serde(default = "default_storage_mode")]
    pub storage_mode: String,
    /// Capture-mode output: absolute path / leaf name / sha256 of the flat
    /// PDF written to the business directory. `None` for `internal` jobs.
    #[serde(default)]
    pub output_path: Option<String>,
    #[serde(default)]
    pub output_filename: Option<String>,
    #[serde(default)]
    pub output_sha256: Option<String>,
    /// State of the destination file *before* this capture overwrote it, for
    /// traceability across same-name overwrites. All `None` when nothing was
    /// overwritten (or for `internal` jobs).
    #[serde(default)]
    pub previous_output_exists: Option<bool>,
    #[serde(default)]
    pub previous_output_size_bytes: Option<i64>,
    #[serde(default)]
    pub previous_output_sha256: Option<String>,
    #[serde(default)]
    pub previous_output_modified_at: Option<String>,
    /// Source identifiers carried from the print ticket: the effective job
    /// name and the raw document name (e.g. `1111.txt - 记事本`).
    #[serde(default)]
    pub source_job_name: Option<String>,
    #[serde(default)]
    pub source_document_name: Option<String>,
}

pub fn default_storage_mode() -> String {
    "internal".to_string()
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
pub struct LogRecord {
    pub id: i64,
    pub source: String,
    pub level: String,
    pub target: Option<String>,
    pub message: String,
    pub fields_json: Option<String>,
    pub text: String,
    pub job_id: Option<String>,
    pub connection_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct CreateLogRecord {
    pub source: String,
    pub level: String,
    pub target: Option<String>,
    pub message: String,
    pub fields_json: Option<String>,
    pub text: String,
    pub job_id: Option<String>,
    pub connection_id: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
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

/// DB insert payload for a capture-mode (`storage_mode = capture_pdf_dir`)
/// job. The PDF is already written to the business directory by the caller;
/// this only records the completed job row + queryable metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateCaptureJobRecord {
    pub id: String,
    pub name: Option<String>,
    pub printer: String,
    pub size_bytes: i64,
    pub output_path: String,
    pub output_filename: String,
    pub output_sha256: String,
    pub previous_output_exists: bool,
    pub previous_output_size_bytes: Option<i64>,
    pub previous_output_sha256: Option<String>,
    pub previous_output_modified_at: Option<String>,
    pub source_job_name: Option<String>,
    pub source_document_name: Option<String>,
    pub webhook_url: Option<String>,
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
    pub allow_internal_hosts: bool,
    pub payload_json: String,
    pub attempts: i64,
    pub max_attempts: i64,
    pub next_attempt_at: DateTime<Utc>,
}

pub fn now() -> DateTime<Utc> {
    Utc::now()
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
