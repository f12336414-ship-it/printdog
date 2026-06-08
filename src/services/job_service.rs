use crate::config::Config;
use crate::db::Db;
use crate::models::{CreateCaptureJobRecord, CreateJobRecord, Job, JobStatus, now};
use crate::runtime::LimitGuards;
use crate::{perf, storage, webhook};
use anyhow::anyhow;
use serde::Serialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncReadExt;
use tokio::sync::OwnedSemaphorePermit;

#[derive(Clone)]
pub struct JobService {
    db: Db,
    config: Arc<Config>,
    limits: LimitGuards,
}

impl JobService {
    pub fn new(db: Db, config: Arc<Config>, limits: LimitGuards) -> Self {
        Self { db, config, limits }
    }

    pub fn new_upload(&self, idempotency_key: Option<String>) -> PendingJobUpload {
        self.new_document_upload(idempotency_key, "input.pdf", true)
    }

    pub fn new_document_upload(
        &self,
        idempotency_key: Option<String>,
        input_filename: impl Into<String>,
        require_pdf: bool,
    ) -> PendingJobUpload {
        let job_id = storage::new_job_id();
        let tmp_path = storage::tmp_upload_path(&self.config.storage_path(), &job_id);
        PendingJobUpload {
            job_id,
            tmp_path,
            input_filename: input_filename.into(),
            require_pdf,
            name: None,
            printer: None,
            original_filename: None,
            content_type: None,
            idempotency_key,
            webhook_url: None,
            size_bytes: 0,
            saw_pdf_header: false,
            wrote_file: false,
            ticket_paper_size_mm: None,
            ticket_orientation: None,
            ticket_copies: None,
            ticket_color_mode: None,
            ticket_duplex: None,
        }
    }

    pub async fn acquire_upload_permit(&self) -> Result<OwnedSemaphorePermit, JobServiceError> {
        self.limits
            .inflight_uploads
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| JobServiceError::Internal(anyhow!("upload limiter is closed: {err}")))
    }

    pub async fn create_job(
        &self,
        upload: PendingJobUpload,
    ) -> Result<CreateJobOutcome, JobServiceError> {
        let permit_started = Instant::now();
        let upload_permit = self.acquire_upload_permit().await?;
        let permit_wait_ms = perf::elapsed_ms(permit_started);
        self.create_job_with_reserved_upload_permit(upload, upload_permit, permit_wait_ms)
            .await
    }

    pub async fn create_job_with_upload_permit(
        &self,
        upload: PendingJobUpload,
        upload_permit: OwnedSemaphorePermit,
    ) -> Result<CreateJobOutcome, JobServiceError> {
        self.create_job_with_reserved_upload_permit(upload, upload_permit, 0)
            .await
    }

    async fn create_job_with_reserved_upload_permit(
        &self,
        mut upload: PendingJobUpload,
        _upload_permit: OwnedSemaphorePermit,
        permit_wait_ms: u64,
    ) -> Result<CreateJobOutcome, JobServiceError> {
        let total_started = Instant::now();
        let incoming_job_id = upload.job_id.clone();
        let incoming_size_bytes = upload.size_bytes;
        let storage_root = self.config.storage_path();
        let ensure_layout_started = Instant::now();
        storage::ensure_layout(&storage_root).await?;
        let ensure_layout_ms = perf::elapsed_ms(ensure_layout_started);

        let validate_started = Instant::now();
        if let Err(err) = validate_upload(&upload) {
            storage::remove_file_if_exists(&upload.tmp_path).await;
            tracing::warn!(
                target: "printdog::perf",
                job_id = %incoming_job_id,
                size_bytes = incoming_size_bytes,
                permit_wait_ms,
                ensure_layout_ms,
                validate_ms = perf::elapsed_ms(validate_started),
                total_ms = perf::elapsed_ms(total_started),
                error = %err,
                "perf job.create"
            );
            return Err(err);
        }
        if let Some(url) = upload.webhook_url.as_deref() {
            match webhook::validate_webhook_url(url) {
                Ok(url) => upload.webhook_url = Some(url),
                Err(err) => {
                    storage::remove_file_if_exists(&upload.tmp_path).await;
                    tracing::warn!(
                        target: "printdog::perf",
                        job_id = %incoming_job_id,
                        size_bytes = incoming_size_bytes,
                        permit_wait_ms,
                        ensure_layout_ms,
                        validate_ms = perf::elapsed_ms(validate_started),
                        total_ms = perf::elapsed_ms(total_started),
                        error = %err,
                        "perf job.create"
                    );
                    return Err(JobServiceError::bad_request(err));
                }
            }
        }
        let validate_ms = perf::elapsed_ms(validate_started);

        let printer = upload
            .printer
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        let printer_for_check = printer.clone();
        let printer_check_started = Instant::now();
        if let Err(err) = self
            .db
            .blocking(move |db| db.require_enabled_printer(&printer_for_check))
            .await
        {
            storage::remove_file_if_exists(&upload.tmp_path).await;
            tracing::warn!(
                target: "printdog::perf",
                job_id = %incoming_job_id,
                printer = %printer,
                size_bytes = incoming_size_bytes,
                permit_wait_ms,
                ensure_layout_ms,
                validate_ms,
                printer_check_ms = perf::elapsed_ms(printer_check_started),
                total_ms = perf::elapsed_ms(total_started),
                error = %err,
                "perf job.create"
            );
            return Err(JobServiceError::bad_request(err));
        }
        let printer_check_ms = perf::elapsed_ms(printer_check_started);

        let mut idempotency_check_ms = 0;
        if let Some(key) = upload.idempotency_key.as_deref() {
            let key = key.to_string();
            let idempotency_started = Instant::now();
            match self
                .db
                .blocking(move |db| db.find_job_by_idempotency_key(&key))
                .await
            {
                Ok(Some(existing)) => {
                    idempotency_check_ms = perf::elapsed_ms(idempotency_started);
                    storage::remove_file_if_exists(&upload.tmp_path).await;
                    tracing::info!(
                        target: "printdog::perf",
                        job_id = %existing.id,
                        incoming_job_id = %incoming_job_id,
                        printer = %existing.printer,
                        idempotent = true,
                        size_bytes = existing.size_bytes,
                        permit_wait_ms,
                        ensure_layout_ms,
                        validate_ms,
                        printer_check_ms,
                        idempotency_check_ms,
                        total_ms = perf::elapsed_ms(total_started),
                        "perf job.create"
                    );
                    return Ok(CreateJobOutcome::idempotent(existing));
                }
                Ok(None) => {
                    idempotency_check_ms = perf::elapsed_ms(idempotency_started);
                }
                Err(err) => {
                    idempotency_check_ms = perf::elapsed_ms(idempotency_started);
                    storage::remove_file_if_exists(&upload.tmp_path).await;
                    tracing::warn!(
                        target: "printdog::perf",
                        job_id = %incoming_job_id,
                        printer = %printer,
                        size_bytes = incoming_size_bytes,
                        permit_wait_ms,
                        ensure_layout_ms,
                        validate_ms,
                        printer_check_ms,
                        idempotency_check_ms,
                        total_ms = perf::elapsed_ms(total_started),
                        error = %err,
                        "perf job.create"
                    );
                    return Err(err.into());
                }
            }
        }

        let metadata = UploadMetadata {
            id: upload.job_id.clone(),
            name: upload.name.clone(),
            printer: printer.clone(),
            original_filename: upload.original_filename.clone(),
            input_filename: upload.input_filename.clone(),
            content_type: upload.content_type.clone(),
            size_bytes: upload.size_bytes,
            idempotency_key: upload.idempotency_key.clone(),
            webhook_url: upload.webhook_url.clone(),
            submitted_at: now().to_rfc3339(),
            ticket_paper_size_mm: upload.ticket_paper_size_mm,
            ticket_orientation: upload.ticket_orientation.clone(),
            ticket_copies: upload.ticket_copies,
            ticket_color_mode: upload.ticket_color_mode.clone(),
            ticket_duplex: upload.ticket_duplex.clone(),
        };

        let job_id = upload.job_id.clone();
        let persist_started = Instant::now();
        let (input_path, metadata_path) = match storage::persist_upload(
            &storage_root,
            &job_id,
            &upload.tmp_path,
            &upload.input_filename,
            &metadata,
        )
        .await
        {
            Ok(paths) => paths,
            Err(err) => {
                storage::remove_file_if_exists(&upload.tmp_path).await;
                tracing::warn!(
                    target: "printdog::perf",
                    job_id = %incoming_job_id,
                    printer = %printer,
                    size_bytes = incoming_size_bytes,
                    permit_wait_ms,
                    ensure_layout_ms,
                    validate_ms,
                    printer_check_ms,
                    idempotency_check_ms,
                    persist_ms = perf::elapsed_ms(persist_started),
                    total_ms = perf::elapsed_ms(total_started),
                    error = %err,
                    "perf job.create"
                );
                return Err(err.into());
            }
        };
        let persist_ms = perf::elapsed_ms(persist_started);

        let record = CreateJobRecord {
            id: job_id.clone(),
            name: upload.name,
            printer: printer.clone(),
            original_filename: upload.original_filename,
            file_path: input_path.to_string_lossy().to_string(),
            metadata_path: metadata_path.to_string_lossy().to_string(),
            content_type: upload.content_type,
            size_bytes: upload.size_bytes as i64,
            idempotency_key: upload.idempotency_key.clone(),
            webhook_url: upload.webhook_url,
            max_attempts: self.config.worker.max_attempts,
        };

        let db_create_started = Instant::now();
        match self.db.blocking(move |db| db.create_job(record)).await {
            Ok(job) => {
                tracing::info!(
                    target: "printdog::perf",
                    job_id = %job.id,
                    printer = %job.printer,
                    idempotent = false,
                    size_bytes = job.size_bytes,
                    permit_wait_ms,
                    ensure_layout_ms,
                    validate_ms,
                    printer_check_ms,
                    idempotency_check_ms,
                    persist_ms,
                    db_create_ms = perf::elapsed_ms(db_create_started),
                    total_ms = perf::elapsed_ms(total_started),
                    "perf job.create"
                );
                Ok(CreateJobOutcome::created(job))
            }
            Err(err) => {
                let db_create_ms = perf::elapsed_ms(db_create_started);
                let _ = storage::remove_job_dir_if_exists(&storage_root, &job_id).await;
                if let Some(key) = upload.idempotency_key.as_deref() {
                    let key = key.to_string();
                    let idempotency_retry_started = Instant::now();
                    if let Some(existing) = self
                        .db
                        .blocking(move |db| db.find_job_by_idempotency_key(&key))
                        .await?
                    {
                        tracing::info!(
                            target: "printdog::perf",
                            job_id = %existing.id,
                            incoming_job_id = %incoming_job_id,
                            printer = %existing.printer,
                            idempotent = true,
                            size_bytes = existing.size_bytes,
                            permit_wait_ms,
                            ensure_layout_ms,
                            validate_ms,
                            printer_check_ms,
                            idempotency_check_ms,
                            persist_ms,
                            db_create_ms,
                            idempotency_retry_ms = perf::elapsed_ms(idempotency_retry_started),
                            total_ms = perf::elapsed_ms(total_started),
                            "perf job.create"
                        );
                        return Ok(CreateJobOutcome::idempotent(existing));
                    }
                }
                tracing::warn!(
                    target: "printdog::perf",
                    job_id = %incoming_job_id,
                    printer = %printer,
                    size_bytes = incoming_size_bytes,
                    permit_wait_ms,
                    ensure_layout_ms,
                    validate_ms,
                    printer_check_ms,
                    idempotency_check_ms,
                    persist_ms,
                    db_create_ms,
                    total_ms = perf::elapsed_ms(total_started),
                    error = %err,
                    "perf job.create"
                );
                Err(err.into())
            }
        }
    }

    pub async fn create_job_from_local_path(
        &self,
        input: LocalFileJobInput,
    ) -> Result<CreateJobOutcome, JobServiceError> {
        let total_started = Instant::now();
        if !self.config.local_file.enabled {
            return Err(JobServiceError::bad_request(anyhow!(
                "local file submission is disabled"
            )));
        }

        if self.config.local_file.allowed_roots.is_empty() {
            return Err(JobServiceError::bad_request(anyhow!(
                "local file allowed_roots is empty"
            )));
        }

        let source_path = tokio::fs::canonicalize(&input.path).await.map_err(|err| {
            JobServiceError::bad_request(anyhow!("invalid local file path: {err}"))
        })?;
        let allowed_roots = canonical_allowed_roots(&self.config.local_file.allowed_roots).await?;
        if !path_is_under_allowed_roots(&source_path, &allowed_roots) {
            return Err(JobServiceError::bad_request(anyhow!(
                "local file path is outside configured allowed_roots"
            )));
        }

        let metadata = tokio::fs::metadata(&source_path).await.map_err(|err| {
            JobServiceError::bad_request(anyhow!("failed to read local file metadata: {err}"))
        })?;
        if !metadata.is_file() {
            return Err(JobServiceError::bad_request(anyhow!(
                "local file path must point to a file"
            )));
        }

        let filename = source_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("input.bin")
            .to_string();
        let content_type = input
            .content_type
            .clone()
            .or_else(|| infer_content_type(&source_path));
        let mut upload =
            self.new_document_upload(input.idempotency_key.clone(), filename.clone(), false);
        upload.printer = Some(input.printer);
        upload.name = input.name;
        upload.original_filename = Some(filename.clone());
        upload.input_filename = filename;
        upload.content_type = content_type;
        upload.webhook_url = input.webhook_url;
        upload.size_bytes = metadata.len();
        upload.saw_pdf_header = file_starts_with(&source_path, b"%PDF-").await?;
        upload.wrote_file = true;

        if let Some(parent) = upload.tmp_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::copy(&source_path, &upload.tmp_path).await?;
        tracing::info!(
            target: "printdog::perf",
            job_id = %upload.job_id,
            source_path = %source_path.display(),
            size_bytes = upload.size_bytes,
            duration_ms = perf::elapsed_ms(total_started),
            "perf local_file.copy"
        );

        self.create_job(upload).await
    }

    /// Record a capture-mode job whose PDF the caller has already written to
    /// `[capture].pdf_dir`. No internal storage, no `persist_upload`, and no
    /// enabled-printer requirement (capture-only does not print). The row is
    /// inserted directly as `completed`.
    pub async fn create_completed_capture_job(
        &self,
        input: CaptureJobInput,
    ) -> Result<Job, JobServiceError> {
        let _upload_permit = self
            .limits
            .inflight_uploads
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| JobServiceError::Internal(anyhow!("upload limiter is closed: {err}")))?;
        let webhook_url = input
            .webhook_url
            .as_deref()
            .map(webhook::validate_webhook_url)
            .transpose()
            .map_err(JobServiceError::bad_request)?;
        let record = CreateCaptureJobRecord {
            id: input.job_id,
            name: input.name,
            printer: input.printer,
            size_bytes: input.size_bytes,
            output_path: input.output_path,
            output_filename: input.output_filename,
            output_sha256: input.output_sha256,
            previous_output_exists: input.previous_output_exists,
            previous_output_size_bytes: input.previous_output_size_bytes,
            previous_output_sha256: input.previous_output_sha256,
            previous_output_modified_at: input.previous_output_modified_at,
            source_job_name: input.source_job_name,
            source_document_name: input.source_document_name,
            webhook_url,
        };
        let job = self
            .db
            .blocking(move |db| db.create_completed_capture_job(record))
            .await?;
        webhook::enqueue_terminal_delivery(self.db.clone(), self.config.clone(), job.clone())
            .await?;
        Ok(job)
    }

    pub async fn cancel_job(&self, id: &str) -> Result<Job, JobServiceError> {
        let id = id.to_string();
        let job = self
            .db
            .blocking(move |db| db.cancel_job(&id))
            .await
            .map_err(JobServiceError::not_found)?;
        if job.status == JobStatus::Canceled {
            webhook::enqueue_terminal_delivery(self.db.clone(), self.config.clone(), job.clone())
                .await?;
        }
        Ok(job)
    }

    pub async fn retry_job(&self, id: &str) -> Result<Job, JobServiceError> {
        let id = id.to_string();
        self.db
            .blocking(move |db| db.retry_job(&id))
            .await
            .map_err(JobServiceError::bad_request)
    }
}

/// Service-level input for a capture-mode completed job. The PDF bytes have
/// already been written to the business directory by the pipe acceptor; this
/// carries only the metadata to persist.
#[derive(Debug, Clone)]
pub struct CaptureJobInput {
    pub job_id: String,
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

#[derive(Debug, Clone)]
pub struct LocalFileJobInput {
    pub path: PathBuf,
    pub printer: String,
    pub name: Option<String>,
    pub content_type: Option<String>,
    pub idempotency_key: Option<String>,
    pub webhook_url: Option<String>,
}

#[derive(Debug)]
pub struct PendingJobUpload {
    pub job_id: String,
    pub tmp_path: PathBuf,
    pub input_filename: String,
    pub require_pdf: bool,
    pub name: Option<String>,
    pub printer: Option<String>,
    pub original_filename: Option<String>,
    pub content_type: Option<String>,
    pub idempotency_key: Option<String>,
    pub webhook_url: Option<String>,
    pub size_bytes: u64,
    pub saw_pdf_header: bool,
    pub wrote_file: bool,
    /// PrintTicket-derived fields. Populated by the v4 pipe acceptor from
    /// `PrintTicket` it parses out of the wire frame; left as `None` for
    /// REST/API uploads that don't carry a PrintTicket. Persisted into
    /// `metadata.json` alongside the rest of `UploadMetadata` so callers
    /// can introspect what the spooler told us about the user's paper /
    /// orientation / copies selection.
    pub ticket_paper_size_mm: Option<[f64; 2]>,
    pub ticket_orientation: Option<String>,
    pub ticket_copies: Option<u32>,
    pub ticket_color_mode: Option<String>,
    pub ticket_duplex: Option<String>,
}

async fn canonical_allowed_roots(roots: &[String]) -> Result<Vec<PathBuf>, JobServiceError> {
    let mut canonical = Vec::new();
    for root in roots {
        let trimmed = root.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = tokio::fs::canonicalize(trimmed).await.map_err(|err| {
            JobServiceError::bad_request(anyhow!(
                "invalid local file allowed_root '{trimmed}': {err}"
            ))
        })?;
        canonical.push(path);
    }
    if canonical.is_empty() {
        return Err(JobServiceError::bad_request(anyhow!(
            "local file allowed_roots is empty"
        )));
    }
    Ok(canonical)
}

fn path_is_under_allowed_roots(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

async fn file_starts_with(path: &Path, prefix: &[u8]) -> Result<bool, JobServiceError> {
    let mut file = tokio::fs::File::open(path).await.map_err(|err| {
        JobServiceError::bad_request(anyhow!("failed to open local file for validation: {err}"))
    })?;
    let mut buffer = vec![0; prefix.len()];
    let read = file.read(&mut buffer).await?;
    Ok(read >= prefix.len() && buffer == prefix)
}

fn infer_content_type(path: &Path) -> Option<String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())?;
    let content_type = match extension.as_str() {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "bmp" => "image/bmp",
        "pwg" => "image/pwg-raster",
        "txt" => "text/plain",
        "rtf" => "application/rtf",
        _ => return None,
    };
    Some(content_type.to_string())
}

#[derive(Debug)]
pub struct CreateJobOutcome {
    pub job: Job,
    pub idempotent: bool,
}

impl CreateJobOutcome {
    fn created(job: Job) -> Self {
        Self {
            job,
            idempotent: false,
        }
    }

    fn idempotent(job: Job) -> Self {
        Self {
            job,
            idempotent: true,
        }
    }
}

#[derive(Debug)]
pub enum JobServiceError {
    BadRequest(String),
    NotFound(String),
    Internal(anyhow::Error),
}

impl JobServiceError {
    fn bad_request(error: impl fmt::Display) -> Self {
        Self::BadRequest(error.to_string())
    }

    fn not_found(error: impl fmt::Display) -> Self {
        Self::NotFound(error.to_string())
    }
}

impl fmt::Display for JobServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(message) | Self::NotFound(message) => f.write_str(message),
            Self::Internal(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for JobServiceError {}

impl From<anyhow::Error> for JobServiceError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error)
    }
}

impl From<std::io::Error> for JobServiceError {
    fn from(error: std::io::Error) -> Self {
        Self::Internal(error.into())
    }
}

fn validate_upload(upload: &PendingJobUpload) -> Result<(), JobServiceError> {
    if !upload.wrote_file || upload.size_bytes == 0 {
        return Err(JobServiceError::bad_request(anyhow!(
            "file field is required"
        )));
    }
    if upload
        .printer
        .as_deref()
        .unwrap_or_default()
        .trim()
        .is_empty()
    {
        return Err(JobServiceError::bad_request(anyhow!(
            "printer field is required"
        )));
    }

    let filename_is_pdf = upload
        .original_filename
        .as_deref()
        .map(|name| name.to_ascii_lowercase().ends_with(".pdf"))
        .unwrap_or(false);
    let content_type_is_pdf = upload
        .content_type
        .as_deref()
        .map(|value| value.eq_ignore_ascii_case("application/pdf"))
        .unwrap_or(false);

    if upload.require_pdf && !upload.saw_pdf_header && !filename_is_pdf && !content_type_is_pdf {
        return Err(JobServiceError::bad_request(anyhow!(
            "V1 accepts PDF uploads only"
        )));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct UploadMetadata {
    id: String,
    name: Option<String>,
    printer: String,
    original_filename: Option<String>,
    input_filename: String,
    content_type: Option<String>,
    size_bytes: u64,
    idempotency_key: Option<String>,
    webhook_url: Option<String>,
    submitted_at: String,
    /// PrintTicket-derived fields, only populated for v4 pipe uploads.
    /// `skip_serializing_if = Option::is_none` keeps API-only jobs
    /// from gaining empty fields in `metadata.json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_paper_size_mm: Option<[f64; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_orientation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_copies: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_color_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ticket_duplex: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::runtime::LimitGuards;
    use uuid::Uuid;

    #[tokio::test]
    async fn creates_job_from_allowed_local_path() {
        let root = test_root("allowed-local-path");
        let allowed = root.join("allowed");
        let storage_root = root.join("files");
        let db_path = root.join("data").join("printdog.redb");
        tokio::fs::create_dir_all(&allowed).await.unwrap();
        let source = allowed.join("invoice.pdf");
        tokio::fs::write(&source, b"%PDF-1.7\nbody").await.unwrap();

        let service = test_service(
            &db_path,
            &storage_root,
            &[allowed.to_string_lossy().to_string()],
        );
        let outcome = service
            .create_job_from_local_path(LocalFileJobInput {
                path: source.clone(),
                printer: "default".to_string(),
                name: Some("invoice".to_string()),
                content_type: None,
                idempotency_key: Some("local-1".to_string()),
                webhook_url: None,
            })
            .await
            .unwrap();

        assert!(!outcome.idempotent);
        assert_eq!(outcome.job.status, JobStatus::Queued);
        assert_eq!(outcome.job.content_type.as_deref(), Some("application/pdf"));
        let stored = tokio::fs::read(&outcome.job.file_path).await.unwrap();
        assert_eq!(stored, b"%PDF-1.7\nbody");

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn rejects_local_path_outside_allowed_roots() {
        let root = test_root("reject-local-path");
        let allowed = root.join("allowed");
        let outside = root.join("outside");
        let storage_root = root.join("files");
        let db_path = root.join("data").join("printdog.redb");
        tokio::fs::create_dir_all(&allowed).await.unwrap();
        tokio::fs::create_dir_all(&outside).await.unwrap();
        let source = outside.join("invoice.pdf");
        tokio::fs::write(&source, b"%PDF-1.7\nbody").await.unwrap();

        let service = test_service(
            &db_path,
            &storage_root,
            &[allowed.to_string_lossy().to_string()],
        );
        let error = service
            .create_job_from_local_path(LocalFileJobInput {
                path: source,
                printer: "default".to_string(),
                name: None,
                content_type: None,
                idempotency_key: None,
                webhook_url: None,
            })
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("outside configured allowed_roots")
        );

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    #[tokio::test]
    async fn completed_capture_job_enqueues_terminal_webhook() {
        let root = test_root("capture-webhook");
        let storage_root = root.join("files");
        let db_path = root.join("data").join("printdog.redb");
        let db = Db::open(&db_path).unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.webhook.url = Some("https://example.com/hook".to_string());
        let config = Arc::new(config);
        let limits = LimitGuards::from_config(&config.limits);
        let service = JobService::new(db.clone(), config, limits);

        let job = service
            .create_completed_capture_job(CaptureJobInput {
                job_id: "job_capture_webhook".to_string(),
                name: Some("1111.txt - Notepad".to_string()),
                printer: "default".to_string(),
                size_bytes: 24,
                output_path: "D:/out/1111.pdf".to_string(),
                output_filename: "1111.pdf".to_string(),
                output_sha256: "a".repeat(64),
                previous_output_exists: false,
                previous_output_size_bytes: None,
                previous_output_sha256: None,
                previous_output_modified_at: None,
                source_job_name: None,
                source_document_name: Some("1111.txt - Notepad".to_string()),
                webhook_url: None,
            })
            .await
            .unwrap();

        assert_eq!(job.status, JobStatus::Completed);
        let outbox = db.due_webhook_outbox(10).unwrap();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].job_id, "job_capture_webhook");
        assert_eq!(outbox[0].event, "completed");

        let _ = tokio::fs::remove_dir_all(root).await;
    }

    fn test_service(db_path: &Path, storage_root: &Path, allowed_roots: &[String]) -> JobService {
        let db = Db::open(db_path).unwrap();
        db.seed_printers(&Config::default().printers).unwrap();
        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.local_file.enabled = true;
        config.local_file.allowed_roots = allowed_roots.to_vec();
        let config = Arc::new(config);
        let limits = LimitGuards::from_config(&config.limits);
        JobService::new(db, config, limits)
    }

    fn test_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("printdog-{name}-{}", Uuid::new_v4()))
    }
}
