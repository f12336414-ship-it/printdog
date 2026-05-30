use crate::api::AppState;
use crate::models::{Job, JobStatus};
use crate::perf;
use crate::services::{JobServiceError, PendingJobUpload};
use crate::storage;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

const TAG_OPERATION_ATTRIBUTES: u8 = 0x01;
const TAG_JOB_ATTRIBUTES: u8 = 0x02;
const TAG_END_OF_ATTRIBUTES: u8 = 0x03;
const TAG_PRINTER_ATTRIBUTES: u8 = 0x04;
const TAG_UNSUPPORTED_ATTRIBUTES: u8 = 0x05;

const TAG_INTEGER: u8 = 0x21;
const TAG_BOOLEAN: u8 = 0x22;
const TAG_ENUM: u8 = 0x23;
const TAG_RESOLUTION: u8 = 0x32;
const TAG_RANGE_OF_INTEGER: u8 = 0x33;
const TAG_TEXT: u8 = 0x41;
const TAG_NAME: u8 = 0x42;
const TAG_KEYWORD: u8 = 0x44;
const TAG_URI: u8 = 0x45;
const TAG_CHARSET: u8 = 0x47;
const TAG_NATURAL_LANGUAGE: u8 = 0x48;
const TAG_MIME_MEDIA_TYPE: u8 = 0x49;

const OP_PRINT_JOB: u16 = 0x0002;
const OP_VALIDATE_JOB: u16 = 0x0004;
const OP_CREATE_JOB: u16 = 0x0005;
const OP_SEND_DOCUMENT: u16 = 0x0006;
const OP_CANCEL_JOB: u16 = 0x0008;
const OP_GET_JOB_ATTRIBUTES: u16 = 0x0009;
const OP_GET_JOBS: u16 = 0x000a;
const OP_GET_PRINTER_ATTRIBUTES: u16 = 0x000b;

const STATUS_SUCCESSFUL_OK: u16 = 0x0000;
const STATUS_SUCCESSFUL_OK_IGNORED_OR_SUBSTITUTED: u16 = 0x0001;
const STATUS_CLIENT_ERROR_BAD_REQUEST: u16 = 0x0400;
const STATUS_CLIENT_ERROR_NOT_FOUND: u16 = 0x0406;
const STATUS_CLIENT_ERROR_DOCUMENT_FORMAT_NOT_SUPPORTED: u16 = 0x040a;
const STATUS_SERVER_ERROR_OPERATION_NOT_SUPPORTED: u16 = 0x0501;
const STATUS_SERVER_ERROR_INTERNAL_ERROR: u16 = 0x0500;

const IPP_JOB_PENDING: i32 = 3;
const IPP_JOB_PROCESSING: i32 = 5;
const IPP_JOB_CANCELED: i32 = 7;
const IPP_JOB_ABORTED: i32 = 8;
const IPP_JOB_COMPLETED: i32 = 9;

const MAX_IPP_ATTRIBUTE_BYTES: usize = 256 * 1024;
const MAX_TRACKED_IPP_JOBS: usize = 4096;
const MAX_GET_JOBS_RESPONSE: usize = 100;
const PENDING_IPP_JOB_TTL: Duration = Duration::from_secs(15 * 60);
const SUBMITTED_IPP_JOB_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const TERMINAL_IPP_JOB_TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Default)]
pub struct IppRuntime {
    next_job_id: Arc<AtomicU32>,
    jobs: Arc<Mutex<HashMap<u32, TrackedIppJob>>>,
}

impl IppRuntime {
    pub fn new() -> Self {
        Self {
            next_job_id: Arc::new(AtomicU32::new(1)),
            jobs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn create_pending(&self, pending: PendingIppJob) -> u32 {
        let id = self.next_id();
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        jobs.insert(
            id,
            TrackedIppJob::new(IppTrackedJobKind::Pending(pending), now),
        );
        enforce_tracked_job_limit(&mut jobs, MAX_TRACKED_IPP_JOBS);
        id
    }

    async fn create_completed_mapping(&self, printdog_job: &Job, name: Option<String>) -> u32 {
        let id = self.next_id();
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        jobs.insert(
            id,
            TrackedIppJob::new(
                IppTrackedJobKind::Submitted {
                    printdog_job_id: printdog_job.id.clone(),
                    name,
                    terminal_seen_at: None,
                },
                now,
            ),
        );
        enforce_tracked_job_limit(&mut jobs, MAX_TRACKED_IPP_JOBS);
        id
    }

    async fn take_pending(&self, id: u32) -> Option<PendingIppJob> {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        match jobs.remove(&id) {
            Some(TrackedIppJob {
                kind: IppTrackedJobKind::Pending(job),
                ..
            }) => Some(job),
            Some(other) => {
                jobs.insert(id, other);
                None
            }
            None => None,
        }
    }

    async fn mark_submitted(&self, ipp_job_id: u32, printdog_job: &Job, name: Option<String>) {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        jobs.insert(
            ipp_job_id,
            TrackedIppJob::new(
                IppTrackedJobKind::Submitted {
                    printdog_job_id: printdog_job.id.clone(),
                    name,
                    terminal_seen_at: None,
                },
                now,
            ),
        );
        enforce_tracked_job_limit(&mut jobs, MAX_TRACKED_IPP_JOBS);
    }

    async fn get_submitted(&self, ipp_job_id: u32) -> Option<(String, Option<String>)> {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        let tracked = jobs.get_mut(&ipp_job_id)?;
        tracked.updated_at = now;
        match &tracked.kind {
            IppTrackedJobKind::Submitted {
                printdog_job_id,
                name,
                ..
            } => Some((printdog_job_id.clone(), name.clone())),
            _ => None,
        }
    }

    async fn submitted_jobs(&self) -> Vec<(u32, String, Option<String>)> {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        let mut submitted = jobs
            .iter()
            .filter_map(|(id, tracked)| match &tracked.kind {
                IppTrackedJobKind::Submitted {
                    printdog_job_id,
                    name,
                    ..
                } => Some((
                    *id,
                    tracked.updated_at,
                    printdog_job_id.clone(),
                    name.clone(),
                )),
                IppTrackedJobKind::Pending(_) => None,
            })
            .collect::<Vec<_>>();
        submitted.sort_by_key(|(_, updated_at, _, _)| *updated_at);
        submitted.reverse();
        submitted
            .into_iter()
            .take(MAX_GET_JOBS_RESPONSE)
            .map(|(id, _, printdog_job_id, name)| (id, printdog_job_id, name))
            .collect()
    }

    async fn mark_job_status(&self, ipp_job_id: u32, status: JobStatus) {
        let now = Instant::now();
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
        let Some(tracked) = jobs.get_mut(&ipp_job_id) else {
            return;
        };
        tracked.updated_at = now;
        if let IppTrackedJobKind::Submitted {
            terminal_seen_at, ..
        } = &mut tracked.kind
        {
            if status.is_terminal() && terminal_seen_at.is_none() {
                *terminal_seen_at = Some(now);
            }
        }
    }

    #[cfg(test)]
    async fn cleanup_at_for_test(&self, now: Instant) {
        let mut jobs = self.jobs.lock().await;
        cleanup_tracked_jobs(&mut jobs, now);
    }

    fn next_id(&self) -> u32 {
        self.next_job_id.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Debug, Clone)]
struct PendingIppJob {
    name: Option<String>,
    document_format: String,
    original_filename: Option<String>,
}

#[derive(Debug, Clone)]
struct TrackedIppJob {
    kind: IppTrackedJobKind,
    created_at: Instant,
    updated_at: Instant,
}

impl TrackedIppJob {
    fn new(kind: IppTrackedJobKind, now: Instant) -> Self {
        Self {
            kind,
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone)]
enum IppTrackedJobKind {
    Pending(PendingIppJob),
    Submitted {
        printdog_job_id: String,
        name: Option<String>,
        terminal_seen_at: Option<Instant>,
    },
}

fn cleanup_tracked_jobs(jobs: &mut HashMap<u32, TrackedIppJob>, now: Instant) {
    jobs.retain(|_, tracked| match &tracked.kind {
        IppTrackedJobKind::Pending(_) => {
            now.duration_since(tracked.created_at) <= PENDING_IPP_JOB_TTL
        }
        IppTrackedJobKind::Submitted {
            terminal_seen_at, ..
        } => {
            let submitted_alive = now.duration_since(tracked.created_at) <= SUBMITTED_IPP_JOB_TTL;
            let terminal_alive = terminal_seen_at
                .map(|seen_at| now.duration_since(seen_at) <= TERMINAL_IPP_JOB_TTL)
                .unwrap_or(true);
            submitted_alive && terminal_alive
        }
    });
}

fn enforce_tracked_job_limit(jobs: &mut HashMap<u32, TrackedIppJob>, max_jobs: usize) {
    if jobs.len() <= max_jobs {
        return;
    }

    let mut by_age = jobs
        .iter()
        .map(|(id, tracked)| (*id, tracked.updated_at))
        .collect::<Vec<_>>();
    by_age.sort_by_key(|(_, updated_at)| *updated_at);
    for (id, _) in by_age.into_iter().take(jobs.len() - max_jobs) {
        jobs.remove(&id);
    }
}

pub async fn handle(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let request_started = Instant::now();
    if !state.config.ipp.enabled {
        return (StatusCode::NOT_FOUND, "IPP endpoint is disabled").into_response();
    }

    tracing::info!(
        host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>"),
        content_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("<missing>"),
        "ipp request received"
    );

    match handle_inner(state, headers, body).await {
        Ok(response) => {
            tracing::info!(
                target: "printdog::perf",
                duration_ms = perf::elapsed_ms(request_started),
                ok = true,
                "perf ipp.request"
            );
            response
        }
        Err(err) => {
            tracing::warn!(
                target: "printdog::perf",
                duration_ms = perf::elapsed_ms(request_started),
                ok = false,
                error = %err,
                "perf ipp.request"
            );
            ipp_response(
                IppVersion { major: 2, minor: 0 },
                STATUS_SERVER_ERROR_INTERNAL_ERROR,
                1,
                |builder| {
                    builder.operation_attrs();
                    builder.basic_operation_attrs();
                    builder.attr_string(TAG_TEXT, "status-message", &err);
                },
            )
        }
    }
}

pub async fn probe(State(state): State<AppState>) -> Response {
    if !state.config.ipp.enabled {
        return (StatusCode::NOT_FOUND, "IPP endpoint is disabled").into_response();
    }

    tracing::info!("ipp probe request received");
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!(
            "{} IPP endpoint\nUse IPP POST requests at {}.\n",
            state.config.ipp.printer_name, state.config.ipp.uri_path
        ),
    )
        .into_response()
}

async fn handle_inner(state: AppState, headers: HeaderMap, body: Body) -> Result<Response, String> {
    let parsed = read_ipp_body(&state, body).await?;
    let printer_uri = printer_uri(&state, &headers);

    let requested_attrs = parsed.request.attr_strings("requested-attributes");
    tracing::info!(
        operation_id = parsed.request.operation_id,
        request_id = parsed.request.request_id,
        has_document = parsed.upload.is_some(),
        requested_attrs = %requested_attrs.join(","),
        "ipp operation parsed"
    );

    let response = match parsed.request.operation_id {
        OP_GET_PRINTER_ATTRIBUTES => get_printer_attributes(&state, &printer_uri, &parsed.request),
        OP_VALIDATE_JOB => validate_job(&state, &parsed.request),
        OP_PRINT_JOB => print_job(&state, &printer_uri, parsed).await?,
        OP_CREATE_JOB => create_job(&state, &printer_uri, parsed.request).await,
        OP_SEND_DOCUMENT => send_document(&state, &printer_uri, parsed).await?,
        OP_GET_JOB_ATTRIBUTES => get_job_attributes(&state, &printer_uri, &parsed.request).await,
        OP_GET_JOBS => get_jobs(&state, &printer_uri, &parsed.request).await,
        OP_CANCEL_JOB => cancel_job(&state, &printer_uri, &parsed.request).await,
        _ => ipp_response(
            parsed.request.version,
            STATUS_SERVER_ERROR_OPERATION_NOT_SUPPORTED,
            parsed.request.request_id,
            |builder| {
                builder.operation_attrs();
                builder.basic_operation_attrs();
                builder.attr_string(
                    TAG_TEXT,
                    "status-message",
                    "operation is not supported by PrintDog",
                );
            },
        ),
    };

    Ok(response)
}

fn get_printer_attributes(state: &AppState, printer_uri: &str, request: &IppRequest) -> Response {
    let printer_more_info = http_printer_info_uri(printer_uri);

    ipp_response(
        request.version,
        STATUS_SUCCESSFUL_OK,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.printer_attrs();
            builder.attr_string(TAG_URI, "printer-uri-supported", printer_uri);
            builder.attr_strings(TAG_KEYWORD, "uri-authentication-supported", &["none"]);
            builder.attr_strings(TAG_KEYWORD, "uri-security-supported", &["none"]);
            builder.attr_string(TAG_NAME, "printer-name", &state.config.ipp.printer_name);
            builder.attr_string(TAG_TEXT, "printer-info", &state.config.ipp.printer_info);
            builder.attr_string(
                TAG_TEXT,
                "printer-make-and-model",
                &state.config.ipp.printer_make_and_model,
            );
            builder.attr_string(TAG_URI, "printer-more-info", &printer_more_info);
            builder.attr_string(TAG_URI, "printer-uuid", &state.config.ipp.printer_uuid);
            builder.attr_string(
                TAG_TEXT,
                "printer-device-id",
                "MFG:PrintDog;MDL:IPP Virtual Printer;CMD:PDF,PWG,JPEG;",
            );
            builder.attr_string(
                TAG_NAME,
                "printer-dns-sd-name",
                &state.config.ipp.printer_name,
            );
            builder.attr_string(TAG_TEXT, "printer-location", "");
            builder.attr_enum("printer-state", 3);
            builder.attr_strings(TAG_KEYWORD, "printer-state-reasons", &["none"]);
            builder.attr_bool("printer-is-accepting-jobs", true);
            builder.attr_integer("queued-job-count", 0);
            builder.attr_strings(TAG_KEYWORD, "ipp-versions-supported", &["1.1", "2.0"]);
            builder.attr_enums(
                "operations-supported",
                &[
                    OP_PRINT_JOB as i32,
                    OP_VALIDATE_JOB as i32,
                    OP_CREATE_JOB as i32,
                    OP_SEND_DOCUMENT as i32,
                    OP_CANCEL_JOB as i32,
                    OP_GET_JOB_ATTRIBUTES as i32,
                    OP_GET_JOBS as i32,
                    OP_GET_PRINTER_ATTRIBUTES as i32,
                ],
            );
            builder.attr_strings(TAG_KEYWORD, "ipp-features-supported", &["ipp-everywhere"]);
            builder.attr_strings(TAG_KEYWORD, "printer-kind", &["document"]);
            builder.attr_bool("multiple-document-jobs-supported", false);
            builder.attr_integer("multiple-operation-time-out", 60);
            builder.attr_string(
                TAG_KEYWORD,
                "multiple-document-handling-default",
                "separate-documents-uncollated-copies",
            );
            builder.attr_strings(
                TAG_KEYWORD,
                "multiple-document-handling-supported",
                &["separate-documents-uncollated-copies"],
            );
            builder.attr_string(TAG_CHARSET, "charset-configured", "utf-8");
            builder.attr_strings(TAG_CHARSET, "charset-supported", &["utf-8"]);
            builder.attr_string(TAG_NATURAL_LANGUAGE, "natural-language-configured", "en-us");
            builder.attr_strings(
                TAG_NATURAL_LANGUAGE,
                "generated-natural-language-supported",
                &["en-us", "zh-cn"],
            );
            builder.attr_string(
                TAG_MIME_MEDIA_TYPE,
                "document-format-default",
                "application/pdf",
            );
            let formats: Vec<&str> = state
                .config
                .ipp
                .document_formats
                .iter()
                .map(String::as_str)
                .collect();
            builder.attr_strings(TAG_MIME_MEDIA_TYPE, "document-format-supported", &formats);
            builder.attr_strings(TAG_KEYWORD, "compression-supported", &["none"]);
            builder.attr_bool("color-supported", true);
            builder.attr_integer("copies-default", 1);
            builder.attr_range("copies-supported", 1, 1);
            builder.attr_strings(TAG_KEYWORD, "media-supported", &["iso_a4_210x297mm"]);
            builder.attr_string(TAG_KEYWORD, "media-default", "iso_a4_210x297mm");
            builder.attr_strings(TAG_KEYWORD, "media-ready", &["iso_a4_210x297mm"]);
            builder.attr_strings(TAG_KEYWORD, "sides-supported", &["one-sided"]);
            builder.attr_string(TAG_KEYWORD, "sides-default", "one-sided");
            builder.attr_enum("finishings-default", 3);
            builder.attr_enums("finishings-supported", &[3]);
            builder.attr_integer("number-up-default", 1);
            builder.attr_integer("number-up-supported", 1);
            builder.attr_bool("page-ranges-supported", false);
            builder.attr_enum("orientation-requested-default", 3);
            builder.attr_enums("orientation-requested-supported", &[3, 4, 5, 6]);
            builder.attr_strings(TAG_KEYWORD, "pdl-override-supported", &["not-attempted"]);
            builder.attr_string(TAG_KEYWORD, "job-sheets-default", "none");
            builder.attr_strings(TAG_KEYWORD, "job-sheets-supported", &["none"]);
            builder.attr_resolution("printer-resolution-default", 600, 600, 3);
            builder.attr_resolutions(
                "printer-resolution-supported",
                &[(300, 300, 3), (600, 600, 3)],
            );
            builder.attr_strings(
                TAG_KEYWORD,
                "job-creation-attributes-supported",
                &[
                    "copies",
                    "document-format",
                    "document-name",
                    "finishings",
                    "ipp-attribute-fidelity",
                    "job-name",
                    "media",
                    "orientation-requested",
                    "page-ranges",
                    "pdl-override",
                    "print-color-mode",
                    "print-quality",
                    "printer-resolution",
                    "sides",
                ],
            );
            builder.attr_strings(
                TAG_KEYWORD,
                "which-jobs-supported",
                &[
                    "not-completed",
                    "completed",
                    "all",
                    "pending",
                    "processing",
                    "canceled",
                    "aborted",
                ],
            );
            builder.attr_strings(
                TAG_KEYWORD,
                "print-color-mode-supported",
                &["color", "monochrome"],
            );
            builder.attr_string(TAG_KEYWORD, "print-color-mode-default", "color");
            builder.attr_enum("print-quality-default", 4);
            builder.attr_enums("print-quality-supported", &[3, 4, 5]);
            builder.attr_integer("pages-per-minute", 20);
            builder.attr_integer("pages-per-minute-color", 10);
        },
    )
}

fn validate_job(state: &AppState, request: &IppRequest) -> Response {
    let format = request_document_format(state, request);
    let (status, message) = if document_format_supported(state, &format) {
        (STATUS_SUCCESSFUL_OK, "job accepted")
    } else {
        (
            STATUS_CLIENT_ERROR_DOCUMENT_FORMAT_NOT_SUPPORTED,
            "document format is not supported",
        )
    };

    ipp_response(request.version, status, request.request_id, |builder| {
        builder.operation_attrs();
        builder.basic_operation_attrs();
        builder.attr_string(TAG_TEXT, "status-message", message);
    })
}

async fn print_job(
    state: &AppState,
    printer_uri: &str,
    parsed: ParsedIppBody,
) -> Result<Response, String> {
    let format = request_document_format(state, &parsed.request);
    if !document_format_supported(state, &format) {
        let response = unsupported_document_format_response(&parsed.request);
        cleanup_upload(parsed.upload).await;
        return Ok(response);
    }

    let Some(upload) = parsed.upload else {
        return Ok(bad_request_response(
            &parsed.request,
            "Print-Job requires document data",
        ));
    };
    let name = job_name(&parsed.request);
    let create_started = Instant::now();
    let outcome = match state.jobs.create_job(upload).await {
        Ok(outcome) => outcome,
        Err(JobServiceError::BadRequest(message)) => {
            return Ok(bad_request_response(&parsed.request, &message));
        }
        Err(JobServiceError::NotFound(message)) => {
            return Ok(not_found_response(&parsed.request, &message));
        }
        Err(err) => return Err(err.to_string()),
    };
    if !outcome.idempotent {
        state.queue_signal.notify_job_available();
    }
    let job = outcome.job;
    let ipp_job_id = state.ipp.create_completed_mapping(&job, name).await;
    tracing::info!(
        target: "printdog::perf",
        job_id = %job.id,
        ipp_job_id,
        idempotent = outcome.idempotent,
        create_job_ms = perf::elapsed_ms(create_started),
        "perf ipp.print_job"
    );

    Ok(job_response(
        parsed.request.version,
        parsed.request.request_id,
        STATUS_SUCCESSFUL_OK,
        printer_uri,
        ipp_job_id,
        &job,
    ))
}

async fn create_job(state: &AppState, printer_uri: &str, request: IppRequest) -> Response {
    let format = request_document_format(state, &request);
    if !document_format_supported(state, &format) {
        return unsupported_document_format_response(&request);
    }

    let name = job_name(&request);
    let pending = PendingIppJob {
        name: name.clone(),
        document_format: format,
        original_filename: document_name(&request).or_else(|| name.clone()),
    };
    let create_started = Instant::now();
    let ipp_job_id = state.ipp.create_pending(pending).await;
    tracing::info!(
        target: "printdog::perf",
        ipp_job_id,
        duration_ms = perf::elapsed_ms(create_started),
        "perf ipp.create_pending"
    );

    ipp_response(
        request.version,
        STATUS_SUCCESSFUL_OK,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.job_attrs();
            builder.attr_string(TAG_URI, "job-uri", &job_uri(printer_uri, ipp_job_id));
            builder.attr_integer("job-id", ipp_job_id as i32);
            builder.attr_enum("job-state", IPP_JOB_PENDING);
            builder.attr_strings(TAG_KEYWORD, "job-state-reasons", &["none"]);
        },
    )
}

async fn send_document(
    state: &AppState,
    printer_uri: &str,
    parsed: ParsedIppBody,
) -> Result<Response, String> {
    let Some(ipp_job_id) = parsed.request.attr_i32("job-id").map(|value| value as u32) else {
        let response = bad_request_response(&parsed.request, "Send-Document requires job-id");
        cleanup_upload(parsed.upload).await;
        return Ok(response);
    };
    let Some(mut upload) = parsed.upload else {
        return Ok(bad_request_response(
            &parsed.request,
            "Send-Document requires document data",
        ));
    };
    let Some(pending) = state.ipp.take_pending(ipp_job_id).await else {
        cleanup_upload(Some(upload)).await;
        return Ok(not_found_response(&parsed.request, "IPP job was not found"));
    };

    upload.name = pending.name.clone();
    upload.original_filename = pending.original_filename.clone();
    upload.content_type = Some(pending.document_format);
    let create_started = Instant::now();
    let outcome = match state.jobs.create_job(upload).await {
        Ok(outcome) => outcome,
        Err(JobServiceError::BadRequest(message)) => {
            return Ok(bad_request_response(&parsed.request, &message));
        }
        Err(JobServiceError::NotFound(message)) => {
            return Ok(not_found_response(&parsed.request, &message));
        }
        Err(err) => return Err(err.to_string()),
    };
    if !outcome.idempotent {
        state.queue_signal.notify_job_available();
    }
    let job = outcome.job;
    state
        .ipp
        .mark_submitted(ipp_job_id, &job, pending.name)
        .await;
    tracing::info!(
        target: "printdog::perf",
        job_id = %job.id,
        ipp_job_id,
        idempotent = outcome.idempotent,
        create_job_ms = perf::elapsed_ms(create_started),
        "perf ipp.send_document"
    );

    Ok(job_response(
        parsed.request.version,
        parsed.request.request_id,
        STATUS_SUCCESSFUL_OK,
        printer_uri,
        ipp_job_id,
        &job,
    ))
}

async fn get_job_attributes(state: &AppState, printer_uri: &str, request: &IppRequest) -> Response {
    let Some(ipp_job_id) = request.attr_i32("job-id").map(|value| value as u32) else {
        return bad_request_response(request, "Get-Job-Attributes requires job-id");
    };
    let Some((printdog_job_id, name)) = state.ipp.get_submitted(ipp_job_id).await else {
        return not_found_response(request, "IPP job was not found");
    };
    let printdog_job_id_for_query = printdog_job_id.clone();
    let job = match state
        .db
        .blocking(move |db| db.get_job(&printdog_job_id_for_query))
        .await
    {
        Ok(job) => job,
        Err(_) => return not_found_response(request, "PrintDog job was not found"),
    };
    state.ipp.mark_job_status(ipp_job_id, job.status).await;

    ipp_response(
        request.version,
        STATUS_SUCCESSFUL_OK,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.job_attrs();
            write_job_attrs(builder, printer_uri, ipp_job_id, &job, name.as_deref());
        },
    )
}

async fn get_jobs(state: &AppState, printer_uri: &str, request: &IppRequest) -> Response {
    let tracked = state.ipp.submitted_jobs().await;
    let mut jobs = Vec::new();
    for (ipp_job_id, printdog_job_id, name) in tracked {
        let query_id = printdog_job_id.clone();
        if let Ok(job) = state.db.blocking(move |db| db.get_job(&query_id)).await {
            state.ipp.mark_job_status(ipp_job_id, job.status).await;
            jobs.push((ipp_job_id, job, name));
        }
    }

    ipp_response(
        request.version,
        STATUS_SUCCESSFUL_OK,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            for (ipp_job_id, job, name) in jobs {
                builder.job_attrs();
                write_job_attrs(builder, printer_uri, ipp_job_id, &job, name.as_deref());
            }
        },
    )
}

async fn cancel_job(state: &AppState, printer_uri: &str, request: &IppRequest) -> Response {
    let Some(ipp_job_id) = request.attr_i32("job-id").map(|value| value as u32) else {
        return bad_request_response(request, "Cancel-Job requires job-id");
    };
    let Some((printdog_job_id, name)) = state.ipp.get_submitted(ipp_job_id).await else {
        return not_found_response(request, "IPP job was not found");
    };
    let job = match state.jobs.cancel_job(&printdog_job_id).await {
        Ok(job) => job,
        Err(_) => return not_found_response(request, "PrintDog job was not found"),
    };
    state.ipp.mark_job_status(ipp_job_id, job.status).await;

    job_response(
        request.version,
        request.request_id,
        STATUS_SUCCESSFUL_OK_IGNORED_OR_SUBSTITUTED,
        printer_uri,
        ipp_job_id,
        &Job { name, ..job },
    )
}

fn job_response(
    version: IppVersion,
    request_id: u32,
    status: u16,
    printer_uri: &str,
    ipp_job_id: u32,
    job: &Job,
) -> Response {
    ipp_response(version, status, request_id, |builder| {
        builder.operation_attrs();
        builder.basic_operation_attrs();
        builder.job_attrs();
        write_job_attrs(builder, printer_uri, ipp_job_id, job, job.name.as_deref());
    })
}

fn write_job_attrs(
    builder: &mut IppResponseBuilder,
    printer_uri: &str,
    ipp_job_id: u32,
    job: &Job,
    name: Option<&str>,
) {
    builder.attr_string(TAG_URI, "job-uri", &job_uri(printer_uri, ipp_job_id));
    builder.attr_integer("job-id", ipp_job_id as i32);
    builder.attr_string(TAG_NAME, "job-name", name.unwrap_or(&job.id));
    builder.attr_enum("job-state", ipp_job_state(job.status));
    builder.attr_strings(TAG_KEYWORD, "job-state-reasons", &["none"]);
}

fn ipp_job_state(status: JobStatus) -> i32 {
    match status {
        JobStatus::Received | JobStatus::Stored | JobStatus::Queued => IPP_JOB_PENDING,
        JobStatus::Processing | JobStatus::Dispatching | JobStatus::Printing => IPP_JOB_PROCESSING,
        JobStatus::Completed => IPP_JOB_COMPLETED,
        JobStatus::Canceled => IPP_JOB_CANCELED,
        JobStatus::Failed | JobStatus::NeedsAttention => IPP_JOB_ABORTED,
    }
}

async fn read_ipp_body(state: &AppState, body: Body) -> Result<ParsedIppBody, String> {
    let read_started = Instant::now();
    let mut stream = body.into_data_stream();
    let mut prefix = Vec::new();
    let mut parsed_request = None;
    let mut upload = None::<PendingJobUpload>;
    let mut file = None::<File>;
    let mut total_bytes = 0usize;
    let mut attribute_bytes = 0usize;
    // Held for the lifetime of the document upload; dropped naturally on return.
    // Acquired only when we know this operation carries a document, so cheap
    // operations like Get-Printer-Attributes don't compete for the cap.
    let mut _upload_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;
    let mut permit_wait_ms: u64 = 0;

    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                cleanup_open_upload(&mut file, upload.as_ref()).await;
                return Err(format!("failed to read IPP body: {err}"));
            }
        };
        total_bytes = total_bytes
            .checked_add(chunk.len())
            .ok_or_else(|| "IPP body is too large".to_string())?;
        if total_bytes > state.config.server.body_limit_bytes {
            cleanup_open_upload(&mut file, upload.as_ref()).await;
            return Err("IPP body exceeds configured body limit".to_string());
        }

        if parsed_request.is_none() {
            prefix.extend_from_slice(&chunk);
            if prefix.len() > MAX_IPP_ATTRIBUTE_BYTES {
                return Err("IPP attribute section is too large".to_string());
            }

            match parse_ipp_prefix(&prefix)? {
                PrefixParse::Incomplete => continue,
                PrefixParse::Complete {
                    request,
                    document_offset,
                } => {
                    attribute_bytes = document_offset;
                    let document_tail = prefix.split_off(document_offset);
                    if operation_has_document(request.operation_id) {
                        let permit_started = Instant::now();
                        let permit = state
                            .limits
                            .inflight_uploads
                            .clone()
                            .acquire_owned()
                            .await
                            .map_err(|err| format!("inflight upload semaphore closed: {err}"))?;
                        permit_wait_ms = perf::elapsed_ms(permit_started);
                        _upload_permit = Some(permit);

                        let mut next_upload = new_upload_for_ipp_document(state, &request);
                        if let Some(parent) = next_upload.tmp_path.parent() {
                            tokio::fs::create_dir_all(parent)
                                .await
                                .map_err(|err| err.to_string())?;
                        }
                        let mut next_file = File::create(&next_upload.tmp_path)
                            .await
                            .map_err(|err| err.to_string())?;
                        if let Err(err) =
                            write_document_chunk(&mut next_upload, &mut next_file, &document_tail)
                                .await
                        {
                            drop(next_file);
                            cleanup_upload(Some(next_upload)).await;
                            return Err(err);
                        }
                        file = Some(next_file);
                        upload = Some(next_upload);
                    }
                    parsed_request = Some(request);
                }
            }
        } else if let (Some(next_upload), Some(next_file)) = (upload.as_mut(), file.as_mut()) {
            if let Err(err) = write_document_chunk(next_upload, next_file, &chunk).await {
                cleanup_open_upload(&mut file, upload.as_ref()).await;
                return Err(err);
            }
        }
    }

    if let Some(next_file) = file.as_mut() {
        if let Err(err) = next_file.flush().await {
            cleanup_open_upload(&mut file, upload.as_ref()).await;
            return Err(err.to_string());
        }
    }

    let Some(request) = parsed_request else {
        return Err("incomplete IPP request".to_string());
    };
    let document_bytes = upload.as_ref().map(|upload| upload.size_bytes).unwrap_or(0);
    tracing::info!(
        target: "printdog::perf",
        operation_id = request.operation_id,
        request_id = request.request_id,
        total_bytes = total_bytes as u64,
        attribute_bytes = attribute_bytes as u64,
        document_bytes,
        permit_wait_ms = permit_wait_ms as u64,
        duration_ms = perf::elapsed_ms(read_started),
        "perf ipp.read_body"
    );

    Ok(ParsedIppBody { request, upload })
}

async fn write_document_chunk(
    upload: &mut PendingJobUpload,
    file: &mut File,
    chunk: &[u8],
) -> Result<(), String> {
    if chunk.is_empty() {
        return Ok(());
    }

    if upload.size_bytes == 0 {
        upload.saw_pdf_header = chunk.starts_with(b"%PDF-");
    }
    upload.size_bytes += chunk.len() as u64;
    upload.wrote_file = true;
    file.write_all(chunk).await.map_err(|err| err.to_string())
}

async fn cleanup_upload(upload: Option<PendingJobUpload>) {
    if let Some(upload) = upload {
        storage::remove_file_if_exists(&upload.tmp_path).await;
    }
}

async fn cleanup_open_upload(file: &mut Option<File>, upload: Option<&PendingJobUpload>) {
    *file = None;
    if let Some(upload) = upload {
        storage::remove_file_if_exists(&upload.tmp_path).await;
    }
}

fn new_upload_for_ipp_document(state: &AppState, request: &IppRequest) -> PendingJobUpload {
    let format = request_document_format(state, request);
    let filename = input_filename_for_document(
        &format,
        document_name(request).or_else(|| job_name(request)),
    );
    let mut upload =
        state
            .jobs
            .new_document_upload(None, filename.clone(), format == "application/pdf");
    upload.printer = Some(state.config.ipp.target_printer.clone());
    upload.name = job_name(request).or_else(|| Some(filename.clone()));
    upload.original_filename = Some(filename);
    upload.content_type = Some(format);
    upload
}

fn request_document_format(state: &AppState, request: &IppRequest) -> String {
    request.attr_string("document-format").unwrap_or_else(|| {
        state
            .config
            .ipp
            .document_formats
            .first()
            .cloned()
            .unwrap_or_else(|| "application/pdf".to_string())
    })
}

fn document_format_supported(state: &AppState, format: &str) -> bool {
    state
        .config
        .ipp
        .document_formats
        .iter()
        .any(|supported| supported.eq_ignore_ascii_case(format))
}

fn input_filename_for_document(format: &str, name: Option<String>) -> String {
    let extension = match format.to_ascii_lowercase().as_str() {
        "application/pdf" => "pdf",
        "image/jpeg" => "jpg",
        "image/pwg-raster" => "pwg",
        "application/octet-stream" => "bin",
        _ => "bin",
    };
    let base = name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("ipp-document");
    let sanitized: String = base
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized
        .rsplit_once('.')
        .map(|(_, ext)| ext.eq_ignore_ascii_case(extension))
        .unwrap_or(false)
    {
        sanitized
    } else {
        format!("{sanitized}.{extension}")
    }
}

fn job_name(request: &IppRequest) -> Option<String> {
    request.attr_string("job-name")
}

fn document_name(request: &IppRequest) -> Option<String> {
    request.attr_string("document-name")
}

fn operation_has_document(operation_id: u16) -> bool {
    matches!(operation_id, OP_PRINT_JOB | OP_SEND_DOCUMENT)
}

fn printer_uri(state: &AppState, headers: &HeaderMap) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{}:{}", state.config.server.host, state.config.server.port));
    format!("ipp://{}{}", host, state.config.ipp.uri_path)
}

fn http_printer_info_uri(printer_uri: &str) -> String {
    let without_scheme = printer_uri
        .strip_prefix("ipp://")
        .or_else(|| printer_uri.strip_prefix("ipps://"))
        .unwrap_or(printer_uri);
    let host = without_scheme
        .split_once('/')
        .map(|(host, _)| host)
        .unwrap_or(without_scheme);
    format!("http://{host}/health")
}

fn job_uri(printer_uri: &str, ipp_job_id: u32) -> String {
    format!("{printer_uri}/jobs/{ipp_job_id}")
}

fn unsupported_document_format_response(request: &IppRequest) -> Response {
    ipp_response(
        request.version,
        STATUS_CLIENT_ERROR_DOCUMENT_FORMAT_NOT_SUPPORTED,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.attr_string(
                TAG_TEXT,
                "status-message",
                "document format is not supported",
            );
        },
    )
}

fn bad_request_response(request: &IppRequest, message: &str) -> Response {
    ipp_response(
        request.version,
        STATUS_CLIENT_ERROR_BAD_REQUEST,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.attr_string(TAG_TEXT, "status-message", message);
        },
    )
}

fn not_found_response(request: &IppRequest, message: &str) -> Response {
    ipp_response(
        request.version,
        STATUS_CLIENT_ERROR_NOT_FOUND,
        request.request_id,
        |builder| {
            builder.operation_attrs();
            builder.basic_operation_attrs();
            builder.attr_string(TAG_TEXT, "status-message", message);
        },
    )
}

#[derive(Debug)]
struct ParsedIppBody {
    request: IppRequest,
    upload: Option<PendingJobUpload>,
}

#[derive(Debug, Clone, Copy)]
struct IppVersion {
    major: u8,
    minor: u8,
}

#[derive(Debug)]
struct IppRequest {
    version: IppVersion,
    operation_id: u16,
    request_id: u32,
    attrs: HashMap<String, Vec<IppValue>>,
}

impl IppRequest {
    fn attr_string(&self, name: &str) -> Option<String> {
        self.attr_strings(name).into_iter().next()
    }

    fn attr_i32(&self, name: &str) -> Option<i32> {
        self.attrs.get(name).and_then(|values| {
            values.iter().find_map(|value| match value {
                IppValue::Integer(value) | IppValue::Enum(value) => Some(*value),
                _ => None,
            })
        })
    }

    fn attr_strings(&self, name: &str) -> Vec<String> {
        self.attrs
            .get(name)
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| match value {
                        IppValue::String(value) => Some(value.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Debug)]
enum IppValue {
    String(String),
    Integer(i32),
    Enum(i32),
    Boolean,
    Bytes,
}

enum PrefixParse {
    Incomplete,
    Complete {
        request: IppRequest,
        document_offset: usize,
    },
}

fn parse_ipp_prefix(buffer: &[u8]) -> Result<PrefixParse, String> {
    if buffer.len() < 8 {
        return Ok(PrefixParse::Incomplete);
    }

    let version = IppVersion {
        major: buffer[0],
        minor: buffer[1],
    };
    let operation_id = u16::from_be_bytes([buffer[2], buffer[3]]);
    let request_id = u32::from_be_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
    let mut attrs = HashMap::new();
    let mut pos = 8usize;
    let mut last_name = String::new();

    while pos < buffer.len() {
        let tag = buffer[pos];
        pos += 1;

        if tag == TAG_END_OF_ATTRIBUTES {
            return Ok(PrefixParse::Complete {
                request: IppRequest {
                    version,
                    operation_id,
                    request_id,
                    attrs,
                },
                document_offset: pos,
            });
        }

        if matches!(
            tag,
            TAG_OPERATION_ATTRIBUTES
                | TAG_JOB_ATTRIBUTES
                | TAG_PRINTER_ATTRIBUTES
                | TAG_UNSUPPORTED_ATTRIBUTES
        ) {
            continue;
        }

        if pos + 2 > buffer.len() {
            return Ok(PrefixParse::Incomplete);
        }
        let name_len = u16::from_be_bytes([buffer[pos], buffer[pos + 1]]) as usize;
        pos += 2;
        if pos + name_len + 2 > buffer.len() {
            return Ok(PrefixParse::Incomplete);
        }
        let name = if name_len == 0 {
            last_name.clone()
        } else {
            let parsed = String::from_utf8_lossy(&buffer[pos..pos + name_len]).to_string();
            last_name = parsed.clone();
            parsed
        };
        pos += name_len;
        let value_len = u16::from_be_bytes([buffer[pos], buffer[pos + 1]]) as usize;
        pos += 2;
        if pos + value_len > buffer.len() {
            return Ok(PrefixParse::Incomplete);
        }
        let value = &buffer[pos..pos + value_len];
        pos += value_len;

        attrs.entry(name).or_default().push(parse_value(tag, value));
    }

    Ok(PrefixParse::Incomplete)
}

fn parse_value(tag: u8, value: &[u8]) -> IppValue {
    match tag {
        TAG_TEXT | TAG_NAME | TAG_KEYWORD | TAG_URI | TAG_CHARSET | TAG_NATURAL_LANGUAGE
        | TAG_MIME_MEDIA_TYPE => IppValue::String(String::from_utf8_lossy(value).to_string()),
        TAG_INTEGER if value.len() == 4 => {
            IppValue::Integer(i32::from_be_bytes([value[0], value[1], value[2], value[3]]))
        }
        TAG_ENUM if value.len() == 4 => {
            IppValue::Enum(i32::from_be_bytes([value[0], value[1], value[2], value[3]]))
        }
        TAG_BOOLEAN if value.len() == 1 => IppValue::Boolean,
        _ => IppValue::Bytes,
    }
}

fn ipp_response(
    version: IppVersion,
    status: u16,
    request_id: u32,
    build: impl FnOnce(&mut IppResponseBuilder),
) -> Response {
    let mut builder = IppResponseBuilder::new(version, status, request_id);
    build(&mut builder);
    builder.finish().into_response()
}

struct IppResponseBuilder {
    bytes: Vec<u8>,
    current_group: Option<u8>,
}

impl IppResponseBuilder {
    fn new(version: IppVersion, status: u16, request_id: u32) -> Self {
        let mut bytes = Vec::new();
        bytes.push(version.major);
        bytes.push(version.minor);
        bytes.extend_from_slice(&status.to_be_bytes());
        bytes.extend_from_slice(&request_id.to_be_bytes());
        Self {
            bytes,
            current_group: None,
        }
    }

    fn operation_attrs(&mut self) {
        self.group(TAG_OPERATION_ATTRIBUTES);
    }

    fn printer_attrs(&mut self) {
        self.group(TAG_PRINTER_ATTRIBUTES);
    }

    fn job_attrs(&mut self) {
        self.group(TAG_JOB_ATTRIBUTES);
    }

    fn basic_operation_attrs(&mut self) {
        self.attr_string(TAG_CHARSET, "attributes-charset", "utf-8");
        self.attr_string(TAG_NATURAL_LANGUAGE, "attributes-natural-language", "en-us");
    }

    fn group(&mut self, tag: u8) {
        self.bytes.push(tag);
        self.current_group = Some(tag);
    }

    fn attr_string(&mut self, tag: u8, name: &str, value: &str) {
        self.attr_raw(tag, name, value.as_bytes());
    }

    fn attr_strings(&mut self, tag: u8, name: &str, values: &[&str]) {
        let mut first = true;
        for value in values {
            self.attr_raw(tag, if first { name } else { "" }, value.as_bytes());
            first = false;
        }
    }

    fn attr_integer(&mut self, name: &str, value: i32) {
        self.attr_raw(TAG_INTEGER, name, &value.to_be_bytes());
    }

    fn attr_enum(&mut self, name: &str, value: i32) {
        self.attr_raw(TAG_ENUM, name, &value.to_be_bytes());
    }

    fn attr_enums(&mut self, name: &str, values: &[i32]) {
        let mut first = true;
        for value in values {
            self.attr_raw(
                TAG_ENUM,
                if first { name } else { "" },
                &value.to_be_bytes(),
            );
            first = false;
        }
    }

    fn attr_bool(&mut self, name: &str, value: bool) {
        self.attr_raw(TAG_BOOLEAN, name, &[u8::from(value)]);
    }

    fn attr_range(&mut self, name: &str, lower: i32, upper: i32) {
        let mut value = Vec::with_capacity(8);
        value.extend_from_slice(&lower.to_be_bytes());
        value.extend_from_slice(&upper.to_be_bytes());
        self.attr_raw(TAG_RANGE_OF_INTEGER, name, &value);
    }

    fn attr_resolution(&mut self, name: &str, cross_feed: i32, feed: i32, unit: u8) {
        let mut value = Vec::with_capacity(9);
        value.extend_from_slice(&cross_feed.to_be_bytes());
        value.extend_from_slice(&feed.to_be_bytes());
        value.push(unit);
        self.attr_raw(TAG_RESOLUTION, name, &value);
    }

    fn attr_resolutions(&mut self, name: &str, values: &[(i32, i32, u8)]) {
        let mut first = true;
        for (cross_feed, feed, unit) in values {
            let mut value = Vec::with_capacity(9);
            value.extend_from_slice(&cross_feed.to_be_bytes());
            value.extend_from_slice(&feed.to_be_bytes());
            value.push(*unit);
            self.attr_raw(TAG_RESOLUTION, if first { name } else { "" }, &value);
            first = false;
        }
    }

    fn attr_raw(&mut self, tag: u8, name: &str, value: &[u8]) {
        self.bytes.push(tag);
        self.bytes
            .extend_from_slice(&(name.len() as u16).to_be_bytes());
        self.bytes.extend_from_slice(name.as_bytes());
        self.bytes
            .extend_from_slice(&(value.len() as u16).to_be_bytes());
        self.bytes.extend_from_slice(value);
    }

    fn finish(mut self) -> ([(header::HeaderName, &'static str); 1], Vec<u8>) {
        self.bytes.push(TAG_END_OF_ATTRIBUTES);
        ([(header::CONTENT_TYPE, "application/ipp")], self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn ipp_request(operation_id: u16, attrs: Vec<(u8, &str, Vec<u8>)>, data: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0x02, 0x00];
        bytes.extend_from_slice(&operation_id.to_be_bytes());
        bytes.extend_from_slice(&7u32.to_be_bytes());
        bytes.push(TAG_OPERATION_ATTRIBUTES);
        for (tag, name, value) in attrs {
            bytes.push(tag);
            bytes.extend_from_slice(&(name.len() as u16).to_be_bytes());
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
            bytes.extend_from_slice(&value);
        }
        bytes.push(TAG_END_OF_ATTRIBUTES);
        bytes.extend_from_slice(data);
        bytes
    }

    #[test]
    fn parses_ipp_prefix_and_document_offset() {
        let request = ipp_request(
            OP_PRINT_JOB,
            vec![(
                TAG_MIME_MEDIA_TYPE,
                "document-format",
                b"application/pdf".to_vec(),
            )],
            b"%PDF-1.7\nbody",
        );

        match parse_ipp_prefix(&request).unwrap() {
            PrefixParse::Complete {
                request: parsed,
                document_offset,
            } => {
                assert_eq!(parsed.operation_id, OP_PRINT_JOB);
                assert_eq!(parsed.request_id, 7);
                assert_eq!(
                    parsed.attr_string("document-format").unwrap(),
                    "application/pdf"
                );
                assert_eq!(&request[document_offset..], b"%PDF-1.7\nbody");
            }
            PrefixParse::Incomplete => panic!("request should be complete"),
        }
    }

    #[test]
    fn encodes_success_response_header() {
        let response = ipp_response(
            IppVersion { major: 2, minor: 0 },
            STATUS_SUCCESSFUL_OK,
            42,
            |builder| {
                builder.operation_attrs();
                builder.basic_operation_attrs();
            },
        );
        let body = response.into_body();
        let bytes = axum::body::to_bytes(body, usize::MAX);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let bytes = runtime.block_on(bytes).unwrap();
        assert_eq!(&bytes[0..8], &[0x02, 0x00, 0x00, 0x00, 0, 0, 0, 42]);
    }

    fn test_job(id: &str, status: JobStatus) -> Job {
        let now = Utc::now();
        Job {
            id: id.to_string(),
            name: Some(id.to_string()),
            printer: "default".to_string(),
            status,
            original_filename: Some(format!("{id}.pdf")),
            file_path: format!("jobs/{id}/document.pdf"),
            metadata_path: format!("jobs/{id}/metadata.json"),
            content_type: Some("application/pdf".to_string()),
            size_bytes: 12,
            idempotency_key: None,
            webhook_url: None,
            attempts: 0,
            max_attempts: 3,
            last_error: None,
            created_at: now,
            updated_at: now,
            queued_at: Some(now),
            started_at: None,
            completed_at: None,
            canceled_at: None,
            storage_mode: "internal".to_string(),
            output_path: None,
            output_filename: None,
            output_sha256: None,
            previous_output_exists: None,
            previous_output_size_bytes: None,
            previous_output_sha256: None,
            previous_output_modified_at: None,
            source_job_name: None,
            source_document_name: None,
        }
    }

    #[tokio::test]
    async fn expires_stale_pending_ipp_jobs() {
        let runtime = IppRuntime::new();
        let ipp_job_id = runtime
            .create_pending(PendingIppJob {
                name: Some("stale".to_string()),
                document_format: "application/pdf".to_string(),
                original_filename: Some("stale.pdf".to_string()),
            })
            .await;
        let expired_at = {
            let jobs = runtime.jobs.lock().await;
            jobs.get(&ipp_job_id).unwrap().created_at + PENDING_IPP_JOB_TTL + Duration::from_secs(1)
        };
        runtime.cleanup_at_for_test(expired_at).await;

        assert!(runtime.take_pending(ipp_job_id).await.is_none());
    }

    #[tokio::test]
    async fn expires_submitted_ipp_jobs_after_ttl() {
        let runtime = IppRuntime::new();
        let job = test_job("job-1", JobStatus::Queued);
        let ipp_job_id = runtime.create_completed_mapping(&job, None).await;
        let expired_at = {
            let jobs = runtime.jobs.lock().await;
            jobs.get(&ipp_job_id).unwrap().created_at
                + SUBMITTED_IPP_JOB_TTL
                + Duration::from_secs(1)
        };
        runtime.cleanup_at_for_test(expired_at).await;

        assert!(runtime.get_submitted(ipp_job_id).await.is_none());
    }

    #[tokio::test]
    async fn expires_terminal_ipp_jobs_after_terminal_ttl() {
        let runtime = IppRuntime::new();
        let job = test_job("job-1", JobStatus::Completed);
        let ipp_job_id = runtime.create_completed_mapping(&job, None).await;
        runtime
            .mark_job_status(ipp_job_id, JobStatus::Completed)
            .await;
        let expired_at = {
            let jobs = runtime.jobs.lock().await;
            let tracked = jobs.get(&ipp_job_id).unwrap();
            if let IppTrackedJobKind::Submitted {
                terminal_seen_at: Some(terminal_seen_at),
                ..
            } = &tracked.kind
            {
                *terminal_seen_at + TERMINAL_IPP_JOB_TTL + Duration::from_secs(1)
            } else {
                panic!("expected submitted job with terminal timestamp");
            }
        };
        runtime.cleanup_at_for_test(expired_at).await;

        assert!(runtime.get_submitted(ipp_job_id).await.is_none());
    }

    #[tokio::test]
    async fn limits_get_jobs_to_recent_submitted_jobs() {
        let runtime = IppRuntime::new();
        for index in 0..(MAX_GET_JOBS_RESPONSE + 5) {
            let job = test_job(&format!("job-{index}"), JobStatus::Queued);
            runtime.create_completed_mapping(&job, None).await;
        }

        let submitted = runtime.submitted_jobs().await;

        assert_eq!(submitted.len(), MAX_GET_JOBS_RESPONSE);
        assert_eq!(submitted[0].1, format!("job-{}", MAX_GET_JOBS_RESPONSE + 4));
    }

    #[test]
    fn trims_oldest_tracked_jobs_when_capacity_is_exceeded() {
        let now = Instant::now();
        let mut jobs = HashMap::new();
        for id in 1..=4 {
            let tracked_at = now + Duration::from_secs(id as u64);
            jobs.insert(
                id,
                TrackedIppJob::new(
                    IppTrackedJobKind::Submitted {
                        printdog_job_id: format!("job-{id}"),
                        name: None,
                        terminal_seen_at: None,
                    },
                    tracked_at,
                ),
            );
        }

        enforce_tracked_job_limit(&mut jobs, 2);

        assert!(!jobs.contains_key(&1));
        assert!(!jobs.contains_key(&2));
        assert!(jobs.contains_key(&3));
        assert!(jobs.contains_key(&4));
    }
}
