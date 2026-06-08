use crate::config::Config;
use crate::db::Db;
use crate::models::JobStatus;
use crate::perf;
use crate::services::{JobService, JobServiceError, LocalFileJobInput, PendingJobUpload};
use crate::worker::QueueSignal;
use anyhow::anyhow;
use axum::body::Body;
use axum::extract::multipart::MultipartError;
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;
use subtle::ConstantTimeEq;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tower_http::trace::TraceLayer;

const MAX_LIST_JOBS_LIMIT: usize = 500;
const MAX_MULTIPART_FIELDS: usize = 32;
const MAX_TEXT_FIELD_BYTES: usize = 16 * 1024;
const INTERNAL_ERROR_MESSAGE: &str = "internal server error";

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub config: Arc<Config>,
    pub config_path: Arc<PathBuf>,
    pub jobs: JobService,
    pub queue_signal: QueueSignal,
}

pub fn router(state: AppState) -> Router {
    let body_limit = state.config.server.body_limit_bytes;
    Router::new()
        .route("/health", get(health))
        .route("/printers", get(list_printers))
        .route("/jobs", post(create_job).get(list_jobs))
        .route("/jobs/from-path", post(create_job_from_path))
        .route("/jobs/{id}", get(get_job))
        .route("/jobs/{id}/events", get(get_job_events))
        .route("/jobs/{id}/cancel", post(cancel_job))
        .route("/jobs/{id}/retry", post(retry_job))
        .merge(crate::admin::router())
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Result<Json<HealthResponse>, ApiError> {
    Ok(Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        database: state.config.database.driver.clone(),
        storage: state.config.storage.driver.clone(),
        print_mode: state.config.print.mode.clone(),
    }))
}

async fn list_printers(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let printers = state.db.blocking(|db| db.list_printers()).await?;
    Ok(Json(json!({ "printers": printers })))
}

async fn list_jobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListJobsQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let status = query
        .status
        .as_deref()
        .map(JobStatus::from_str)
        .transpose()
        .map_err(ApiError::bad_request)?;
    let limit = query.limit.unwrap_or(50).clamp(1, MAX_LIST_JOBS_LIMIT);
    let jobs = state
        .db
        .blocking(move |db| db.list_jobs(status, limit))
        .await?;
    Ok(Json(json!({ "jobs": jobs })))
}

async fn get_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let job = state
        .db
        .blocking(move |db| db.get_job(&id))
        .await
        .map_err(ApiError::not_found)?;
    Ok(Json(json!({ "job": job })))
}

async fn get_job_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let job_id = id.clone();
    let events = state
        .db
        .blocking(move |db| {
            db.get_job(&id)?;
            db.list_events(&job_id)
        })
        .await
        .map_err(ApiError::not_found)?;
    Ok(Json(json!({ "events": events })))
}

async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let job = state.jobs.cancel_job(&id).await?;
    Ok(Json(json!({ "job": job })))
}

async fn retry_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    require_auth(&state, &headers)?;
    let job = state.jobs.retry_job(&id).await?;
    state.queue_signal.notify_job_available();
    Ok(Json(json!({ "job": job })))
}

async fn create_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request_started = Instant::now();
    require_auth(&state, &headers)?;
    let upload_permit = state.jobs.acquire_upload_permit().await?;
    let max_file_bytes = state.config.server.body_limit_bytes as u64;
    let mut upload = state.jobs.new_upload(idempotency_from_headers(&headers));

    let parse_result = async {
        let mut field_count = 0usize;
        while let Some(mut field) = multipart.next_field().await.map_err(ApiError::multipart)? {
            field_count += 1;
            ensure_multipart_field_allowed(field_count)?;
            let field_name = field.name().unwrap_or_default().to_string();
            match field_name.as_str() {
                "file" => {
                    upload.original_filename = field.file_name().map(ToOwned::to_owned);
                    upload.content_type = field.content_type().map(ToOwned::to_owned);
                    write_upload_file(&mut field, &mut upload, max_file_bytes).await?;
                }
                "printer" => upload.printer = optional_text(read_text_field(field).await?),
                "name" => upload.name = optional_text(read_text_field(field).await?),
                "webhook_url" => upload.webhook_url = optional_text(read_text_field(field).await?),
                "idempotency_key" | "idempotency-key" => {
                    upload.idempotency_key = optional_text(read_text_field(field).await?)
                }
                _ => {
                    drain_field(field).await?;
                }
            }
        }
        Ok::<(), ApiError>(())
    }
    .await;
    if let Err(err) = parse_result {
        crate::storage::remove_file_if_exists(&upload.tmp_path).await;
        return Err(err);
    }

    let outcome = match state
        .jobs
        .create_job_with_upload_permit(upload, upload_permit)
        .await
    {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(
                target: "printdog::perf",
                duration_ms = perf::elapsed_ms(request_started),
                error = %err,
                "perf api.create_job"
            );
            return Err(err.into());
        }
    };
    if !outcome.idempotent {
        state.queue_signal.notify_job_available();
    }
    tracing::info!(
        target: "printdog::perf",
        job_id = %outcome.job.id,
        printer = %outcome.job.printer,
        idempotent = outcome.idempotent,
        size_bytes = outcome.job.size_bytes,
        duration_ms = perf::elapsed_ms(request_started),
        "perf api.create_job"
    );
    Ok(Json(json!({
        "job": outcome.job,
        "idempotent": outcome.idempotent
    })))
}

async fn create_job_from_path(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateJobFromPathRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let request_started = Instant::now();
    require_auth(&state, &headers)?;
    let input = LocalFileJobInput {
        path: request.path.into(),
        printer: request.printer,
        name: request.name,
        content_type: request.content_type,
        idempotency_key: request
            .idempotency_key
            .or_else(|| idempotency_from_headers(&headers)),
        webhook_url: request.webhook_url,
    };

    let outcome = match state.jobs.create_job_from_local_path(input).await {
        Ok(outcome) => outcome,
        Err(err) => {
            tracing::warn!(
                target: "printdog::perf",
                duration_ms = perf::elapsed_ms(request_started),
                error = %err,
                "perf api.create_job_from_path"
            );
            return Err(err.into());
        }
    };
    if !outcome.idempotent {
        state.queue_signal.notify_job_available();
    }
    tracing::info!(
        target: "printdog::perf",
        job_id = %outcome.job.id,
        printer = %outcome.job.printer,
        idempotent = outcome.idempotent,
        size_bytes = outcome.job.size_bytes,
        duration_ms = perf::elapsed_ms(request_started),
        "perf api.create_job_from_path"
    );
    Ok(Json(json!({
        "job": outcome.job,
        "idempotent": outcome.idempotent
    })))
}

fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    if !state.config.security.require_auth {
        return Ok(());
    }

    let expected = state
        .config
        .security
        .api_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::internal("authentication is not configured"))?;

    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    let api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim);

    if bearer.is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
        || api_key.is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
    {
        Ok(())
    } else {
        Err(ApiError::unauthorized("missing or invalid API token"))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.ct_eq(right).into()
}

fn ensure_multipart_field_allowed(field_count: usize) -> Result<(), ApiError> {
    if field_count > MAX_MULTIPART_FIELDS {
        return Err(ApiError::bad_request(anyhow!("too many multipart fields")));
    }
    Ok(())
}

async fn read_text_field(
    mut field: axum::extract::multipart::Field<'_>,
) -> Result<String, ApiError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(ApiError::multipart)? {
        if bytes.len().saturating_add(chunk.len()) > MAX_TEXT_FIELD_BYTES {
            return Err(ApiError::bad_request(anyhow!(
                "multipart text field is too large"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(ApiError::bad_request)
}

async fn drain_field(mut field: axum::extract::multipart::Field<'_>) -> Result<(), ApiError> {
    while field.chunk().await.map_err(ApiError::multipart)?.is_some() {}
    Ok(())
}

async fn write_upload_file(
    field: &mut axum::extract::multipart::Field<'_>,
    upload: &mut PendingJobUpload,
    max_file_bytes: u64,
) -> Result<(), ApiError> {
    let upload_started = Instant::now();
    if upload.wrote_file {
        return Err(ApiError::bad_request(anyhow!(
            "only one file field is allowed"
        )));
    }

    if let Some(parent) = upload.tmp_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut file = File::create(&upload.tmp_path).await?;
    let mut checked_first_chunk = false;
    while let Some(chunk) = field.chunk().await.map_err(ApiError::multipart)? {
        if !checked_first_chunk {
            upload.saw_pdf_header = chunk.starts_with(b"%PDF-");
            checked_first_chunk = true;
        }
        let next_size = upload.size_bytes.saturating_add(chunk.len() as u64);
        if next_size > max_file_bytes {
            return Err(ApiError::bad_request(anyhow!(
                "uploaded file exceeds configured body limit"
            )));
        }
        upload.size_bytes = next_size;
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    upload.wrote_file = true;
    tracing::info!(
        target: "printdog::perf",
        job_id = %upload.job_id,
        size_bytes = upload.size_bytes,
        duration_ms = perf::elapsed_ms(upload_started),
        "perf api.upload_file"
    );
    Ok(())
}

fn optional_text(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn idempotency_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("idempotency-key")
        .or_else(|| headers.get("x-idempotency-key"))
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    database: String,
    storage: String,
    print_mode: String,
}

#[derive(Debug, Deserialize)]
struct ListJobsQuery {
    status: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct CreateJobFromPathRequest {
    path: String,
    printer: String,
    name: Option<String>,
    content_type: Option<String>,
    idempotency_key: Option<String>,
    webhook_url: Option<String>,
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn bad_request(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: error.to_string(),
        }
    }

    fn not_found(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: error.to_string(),
        }
    }

    fn unauthorized(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: error.to_string(),
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }

    fn multipart(error: MultipartError) -> Self {
        Self {
            status: error.status(),
            message: error.body_text(),
        }
    }

    fn client_message(&self) -> &str {
        if self.status.is_server_error() {
            INTERNAL_ERROR_MESSAGE
        } else {
            &self.message
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }
}

impl From<JobServiceError> for ApiError {
    fn from(error: JobServiceError) -> Self {
        match error {
            JobServiceError::BadRequest(message) => Self {
                status: StatusCode::BAD_REQUEST,
                message,
            },
            JobServiceError::NotFound(message) => Self {
                status: StatusCode::NOT_FOUND,
                message,
            },
            JobServiceError::Internal(error) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: error.to_string(),
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response<Body> {
        if self.status.is_server_error() {
            tracing::error!(status = %self.status, error = %self.message, "internal API error");
        }
        let message = self.client_message().to_string();
        let body = Json(json!({
            "error": {
                "message": message
            }
        }));
        (self.status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_exact_bytes_only() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secRet"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[test]
    fn multipart_field_count_is_limited() {
        assert!(ensure_multipart_field_allowed(MAX_MULTIPART_FIELDS).is_ok());

        let err = ensure_multipart_field_allowed(MAX_MULTIPART_FIELDS + 1).unwrap_err();

        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "too many multipart fields");
    }

    #[test]
    fn server_error_messages_are_not_exposed_to_clients() {
        let err = ApiError::internal("failed to open D:\\secret\\input.pdf");

        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.client_message(), INTERNAL_ERROR_MESSAGE);
    }

    #[test]
    fn client_error_messages_are_preserved() {
        let err = ApiError::bad_request("invalid printer");

        assert_eq!(err.client_message(), "invalid printer");
    }
}
