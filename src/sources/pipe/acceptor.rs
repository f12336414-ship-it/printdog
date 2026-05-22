//! Windows Named Pipe acceptor for the v4 Render Filter.
//!
//! Single pipe name, multi-instance. Each accepted connection becomes one
//! pending job. Backpressure is enforced via two `LimitGuards`:
//!
//! - `pipe_accepts`: caps how many connections we will *create instances for*
//!   simultaneously. New filter clients block at `CreateFile` until a slot
//!   frees, instead of overwhelming the daemon.
//! - `inflight_uploads`: caps how many connections are *actively writing
//!   bytes to disk* simultaneously, shared with REST and IPP intake.
//!
//! Why one acceptor, many instances? Windows Named Pipes are designed for
//! exactly this pattern: the server holds N "instances" of the same name,
//! and clients connect to whichever is free. Compare to "one pipe per job
//! uuid", which would force every filter to discover the daemon's session
//! and would not survive a daemon restart.

use super::acl::{PipeSecurity, build_v4_pipe_security};
use crate::config::Config;
use crate::models::Job;
use crate::runtime::LimitGuards;
use crate::services::{JobService, JobServiceError, PendingJobUpload};
use crate::worker::QueueSignal;
use crate::{perf, storage};
use printdog_wire::frame::{
    FrameError, FrameFlags, FrameLimits, read_header, read_pdf_into, read_ticket, read_trailer,
};
use printdog_wire::ticket::{PrintTicket, TicketError};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

/// Suffix appended to the configured `pipe.name_prefix` to form the actual
/// listening name. Bumping this is part of breaking the wire protocol.
const PIPE_VERSION_SUFFIX: &str = r"\v1";

pub fn spawn(
    config: Arc<Config>,
    jobs: JobService,
    limits: LimitGuards,
    queue_signal: QueueSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = run(config, jobs, limits, queue_signal).await {
            tracing::error!(error = %err, "pipe acceptor exited with error");
        }
    })
}

async fn run(
    config: Arc<Config>,
    jobs: JobService,
    limits: LimitGuards,
    queue_signal: QueueSignal,
) -> io::Result<()> {
    let pipe_name = format!("{}{}", config.pipe.name_prefix, PIPE_VERSION_SUFFIX);
    let max_instances = config.limits.max_concurrent_pipe_accepts.max(1);
    tracing::info!(
        pipe_name = %pipe_name,
        max_instances = max_instances,
        "pipe acceptor starting"
    );

    let frame_limits = Arc::new(FrameLimits {
        max_ticket_bytes: config.pipe.max_ticket_bytes,
        max_pdf_bytes: config.pipe.max_pdf_bytes,
    });
    let idle_timeout = Duration::from_secs(config.pipe.idle_timeout_secs.max(1));

    // Build the strict v4 DACL once and reuse it for every pipe instance.
    // tokio's create_with_security_attributes_raw reads the descriptor
    // synchronously inside CreateNamedPipeW, so the same `PipeSecurity`
    // can back every server instance — we just need to keep it alive
    // for as long as the acceptor runs.
    //
    // `relax_acl_for_dev = true` opts out and falls back to tokio's
    // default ServerOptions::create() (creator-only ACL). Useful for
    // local dev; do NOT ship enabled.
    let security = if config.pipe.relax_acl_for_dev {
        tracing::warn!(
            "pipe.relax_acl_for_dev = true: skipping strict DACL. v4 filter (LocalService) will NOT be able to connect."
        );
        None
    } else {
        match build_v4_pipe_security() {
            Ok(sec) => {
                tracing::info!(
                    "pipe ACL: strict (LocalSystem + LocalService + Admins + current user)"
                );
                Some(sec)
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to build strict pipe DACL; aborting acceptor");
                return Err(err);
            }
        }
    };

    // First instance must set first_pipe_instance(true) so Windows enforces
    // pipe-name uniqueness for the daemon process. Subsequent instances must
    // pass false. We track this with a flag flipped after the first create.
    let mut first = true;
    loop {
        let accept_permit = limits
            .pipe_accepts
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| io::Error::new(io::ErrorKind::Other, err.to_string()))?;
        let server = create_pipe_instance(&pipe_name, max_instances, first, security.as_ref())?;
        first = false;

        // Block until a filter connects. Cancellation here means the
        // acceptor is being dropped on shutdown; let it propagate.
        if let Err(err) = server.connect().await {
            tracing::warn!(error = %err, "pipe connect failed");
            drop(accept_permit);
            continue;
        }

        let connection_id = uuid::Uuid::new_v4();
        let jobs = jobs.clone();
        let inflight = limits.inflight_uploads.clone();
        let frame_limits = frame_limits.clone();
        let queue_signal = queue_signal.clone();
        let config_for_handler = config.clone();

        tokio::spawn(async move {
            let started = Instant::now();
            let outcome = handle_connection(
                connection_id,
                server,
                config_for_handler,
                jobs,
                inflight,
                frame_limits,
                idle_timeout,
            )
            .await;

            // Hold the permit until handle_connection completes.
            drop(accept_permit);

            match outcome {
                Ok(ConnectionOutcome::Job { job, idempotent }) => {
                    if !idempotent {
                        queue_signal.notify_job_available();
                    }
                    tracing::info!(
                        target: "printdog::perf",
                        connection_id = %connection_id,
                        job_id = %job.id,
                        idempotent,
                        size_bytes = job.size_bytes,
                        duration_ms = perf::elapsed_ms(started),
                        "perf pipe.connection"
                    );
                }
                Ok(ConnectionOutcome::Aborted { reason }) => {
                    tracing::info!(
                        connection_id = %connection_id,
                        reason = %reason,
                        duration_ms = perf::elapsed_ms(started),
                        "pipe job aborted by filter"
                    );
                }
                Err(err) => {
                    tracing::warn!(
                        connection_id = %connection_id,
                        error = %err,
                        duration_ms = perf::elapsed_ms(started),
                        "pipe connection failed"
                    );
                }
            }
        });
    }
}

/// Create a single pipe instance, applying the strict DACL when
/// `security` is `Some`. We always go through
/// `create_with_security_attributes_raw` in the strict path because
/// tokio 1.52's `ServerOptions` does not expose a `security_descriptor()`
/// builder method — that helper is the supported entry point for
/// custom Windows pipe security in this version.
fn create_pipe_instance(
    pipe_name: &str,
    max_instances: usize,
    first: bool,
    security: Option<&PipeSecurity>,
) -> io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .max_instances(max_instances)
        .pipe_mode(tokio::net::windows::named_pipe::PipeMode::Byte);

    match security {
        Some(sec) => {
            // SAFETY: `attributes_ptr()` returns a pointer that is
            // valid for the lifetime of `sec`. tokio reads it once
            // synchronously inside CreateNamedPipeW; we only return
            // after `create_with_security_attributes_raw` does.
            let ptr = sec.attributes_ptr();
            unsafe { opts.create_with_security_attributes_raw(pipe_name, ptr) }
        }
        None => opts.create(pipe_name),
    }
}

#[derive(Debug)]
enum ConnectionOutcome {
    Job { job: Job, idempotent: bool },
    Aborted { reason: String },
}

#[derive(Debug)]
enum AcceptorError {
    Frame(FrameError),
    Ticket(TicketError),
    Service(JobServiceError),
    Io(io::Error),
    IdleTimeout,
}

impl std::fmt::Display for AcceptorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Frame(err) => write!(f, "frame: {err}"),
            Self::Ticket(err) => write!(f, "ticket: {err}"),
            Self::Service(err) => write!(f, "service: {err}"),
            Self::Io(err) => write!(f, "io: {err}"),
            Self::IdleTimeout => f.write_str("pipe idle timeout exceeded"),
        }
    }
}

impl From<FrameError> for AcceptorError {
    fn from(err: FrameError) -> Self {
        Self::Frame(err)
    }
}
impl From<TicketError> for AcceptorError {
    fn from(err: TicketError) -> Self {
        Self::Ticket(err)
    }
}
impl From<JobServiceError> for AcceptorError {
    fn from(err: JobServiceError) -> Self {
        Self::Service(err)
    }
}
impl From<io::Error> for AcceptorError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Generic over the reader so unit tests can inject a `tokio::io::DuplexStream`
/// without standing up a real Named Pipe.
async fn handle_connection<R>(
    connection_id: uuid::Uuid,
    mut reader: R,
    config: Arc<Config>,
    jobs: JobService,
    inflight: Arc<Semaphore>,
    frame_limits: Arc<FrameLimits>,
    idle_timeout: Duration,
) -> Result<ConnectionOutcome, AcceptorError>
where
    R: AsyncRead + Unpin,
{
    let header = with_idle_timeout(idle_timeout, read_header(&mut reader)).await?;

    if header.flags.contains(FrameFlags::ABORT) {
        let ticket_json = with_idle_timeout(
            idle_timeout,
            read_ticket(&mut reader, &header, &frame_limits),
        )
        .await?;
        with_idle_timeout(idle_timeout, read_trailer(&mut reader)).await?;
        return Ok(ConnectionOutcome::Aborted {
            reason: extract_abort_reason(&ticket_json),
        });
    }

    // Acquire upload permit only when we're sure a real document is coming.
    let permit_started = Instant::now();
    let _upload_permit: OwnedSemaphorePermit = inflight
        .acquire_owned()
        .await
        .map_err(|err| AcceptorError::Io(io::Error::new(io::ErrorKind::Other, err.to_string())))?;
    let permit_wait_ms = perf::elapsed_ms(permit_started);

    let ticket_json = with_idle_timeout(
        idle_timeout,
        read_ticket(&mut reader, &header, &frame_limits),
    )
    .await?;
    let ticket = PrintTicket::parse(&ticket_json)?;

    let printer_target = config.ipp.target_printer.clone();
    let job_name = ticket.effective_job_name();
    let input_filename = sanitize_pdf_filename(&ticket.job_uuid, &job_name);
    let mut upload: PendingJobUpload = jobs.new_document_upload(None, input_filename.clone(), true);
    upload.printer = Some(printer_target);
    upload.name = Some(job_name);
    upload.original_filename = Some(input_filename);
    upload.content_type = Some("application/pdf".to_string());
    // PrintTicket selections — preserved into metadata.json so callers can
    // see what the spooler reported for paper / orientation / copies.
    upload.ticket_paper_size_mm = ticket.paper_size_mm;
    upload.ticket_orientation = ticket.orientation.clone();
    upload.ticket_copies = ticket.copies;
    upload.ticket_color_mode = ticket.color_mode.clone();
    upload.ticket_duplex = ticket.duplex.clone();

    if let Some(parent) = upload.tmp_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut tmp_file = File::create(&upload.tmp_path).await?;
    let pdf_started = Instant::now();
    let copied = with_idle_timeout(
        idle_timeout,
        read_pdf_into(&mut reader, header.pdf_len, &mut tmp_file, &frame_limits),
    )
    .await
    .inspect_err(|_| {
        // Best effort: file is in tmp, will be cleaned up by maintenance.
    })?;
    tmp_file.flush().await?;
    let pdf_ms = perf::elapsed_ms(pdf_started);

    if let Err(err) = with_idle_timeout(idle_timeout, read_trailer(&mut reader)).await {
        // Trailer is the daemon's only defense against silent truncation.
        // Drop the partial tmp file so JobService never sees it.
        storage::remove_file_if_exists(&upload.tmp_path).await;
        return Err(err);
    }

    upload.size_bytes = copied;
    upload.saw_pdf_header = pdf_starts_with_header(&upload.tmp_path).await;
    upload.wrote_file = true;

    tracing::info!(
        target: "printdog::perf",
        connection_id = %connection_id,
        ticket_bytes = header.ticket_len as u64,
        pdf_bytes = copied,
        permit_wait_ms,
        pdf_copy_ms = pdf_ms,
        "perf pipe.read_frame"
    );

    let outcome = jobs.create_job(upload).await?;
    Ok(ConnectionOutcome::Job {
        job: outcome.job,
        idempotent: outcome.idempotent,
    })
}

async fn with_idle_timeout<F, T, E>(timeout_dur: Duration, fut: F) -> Result<T, AcceptorError>
where
    F: std::future::Future<Output = Result<T, E>>,
    AcceptorError: From<E>,
{
    match timeout(timeout_dur, fut).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(AcceptorError::IdleTimeout),
    }
}

fn sanitize_pdf_filename(job_uuid: &str, job_name: &str) -> String {
    let candidate = if job_name.trim().is_empty() {
        job_uuid
    } else {
        job_name
    };
    let cleaned: String = candidate
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let base = if cleaned.is_empty() {
        "v4-document".to_string()
    } else {
        cleaned
    };
    if base.to_ascii_lowercase().ends_with(".pdf") {
        base
    } else {
        format!("{base}.pdf")
    }
}

fn extract_abort_reason(ticket_json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(ticket_json)
        .ok()
        .and_then(|v| {
            v.get("reason")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| {
                    v.get("extra")
                        .and_then(|extra| extra.get("reason"))
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                })
        })
        .unwrap_or_else(|| "unspecified".to_string())
}

async fn pdf_starts_with_header(path: &std::path::Path) -> bool {
    use tokio::io::AsyncReadExt;
    let mut file = match File::open(path).await {
        Ok(f) => f,
        Err(_) => return false,
    };
    let mut buf = [0u8; 5];
    matches!(file.read_exact(&mut buf).await, Ok(_)) && &buf == b"%PDF-"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::Db;
    use crate::models::JobStatus;
    use crate::services::JobService;
    use printdog_wire::frame::encode_frame;
    use std::path::PathBuf;
    use tokio::io::AsyncWriteExt;
    use uuid::Uuid;

    #[test]
    fn sanitize_filename_handles_blank_name() {
        let name = sanitize_pdf_filename("uuid-1", "");
        assert_eq!(name, "uuid-1.pdf");
    }

    #[test]
    fn sanitize_filename_replaces_unsafe_chars() {
        let name = sanitize_pdf_filename("u", "Invoice / 042: 中文");
        // 4 trailing underscores: ':', ' ', '中', '文'
        assert_eq!(name, "Invoice___042____.pdf");
    }

    #[test]
    fn sanitize_filename_preserves_existing_extension() {
        let name = sanitize_pdf_filename("u", "doc.PDF");
        assert_eq!(name, "doc.PDF");
    }

    #[test]
    fn ticket_document_name_drives_pipe_filename() {
        let ticket = PrintTicket::parse(
            r#"{"version":1,"job_uuid":"uuid-1","job_name":"spooler job","document_name":"45535064-8-1-0000621107-2-5-10.pdf"}"#,
        )
        .unwrap();
        let job_name = ticket.effective_job_name();
        let input_filename = sanitize_pdf_filename(&ticket.job_uuid, &job_name);
        assert_eq!(job_name, "45535064-8-1-0000621107-2-5-10.pdf");
        assert_eq!(input_filename, "45535064-8-1-0000621107-2-5-10.pdf");
    }

    #[test]
    fn extract_reason_falls_back_to_unspecified() {
        assert_eq!(extract_abort_reason("not json"), "unspecified");
        assert_eq!(extract_abort_reason("{}"), "unspecified");
        assert_eq!(extract_abort_reason(r#"{"reason":"oom"}"#), "oom");
        assert_eq!(
            extract_abort_reason(r#"{"extra":{"reason":"limit"}}"#),
            "limit"
        );
    }

    fn test_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("printdog-pipe-{label}-{}", Uuid::new_v4()))
    }

    async fn build_test_env(label: &str) -> (PathBuf, Arc<Config>, JobService) {
        build_test_env_with_pipe(label, None).await
    }

    /// Like `build_test_env` but lets the caller plug in a unique pipe
    /// name_prefix so the real-Named-Pipe integration test doesn't collide
    /// with other test runs.
    async fn build_test_env_with_pipe(
        label: &str,
        pipe_prefix: Option<&str>,
    ) -> (PathBuf, Arc<Config>, JobService) {
        let root = test_root(label);
        let storage_root = root.join("files");
        let db_path = root.join("printdog.db");
        tokio::fs::create_dir_all(&storage_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.ipp.target_printer = "default".to_string();
        if let Some(prefix) = pipe_prefix {
            config.pipe.enabled = true;
            config.pipe.name_prefix = prefix.to_string();
        }
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = JobService::new(db, config.clone());
        (root, config, jobs)
    }

    /// End-to-end through `handle_connection`: feeds a real wire-v1 frame
    /// over a `tokio::io::duplex` pair, asserts a job is persisted with the
    /// expected payload. This is the integration test that covers everything
    /// from frame parsing through `JobService::create_job`.
    #[tokio::test]
    async fn handle_connection_ingests_full_frame_into_job() {
        let (root, config, jobs) = build_test_env("ok-frame").await;

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","job_name":"itest"}}"#,
            Uuid::new_v4()
        );
        let pdf = b"%PDF-1.7\n... fake body ...\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let inflight = Arc::new(Semaphore::new(4));
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            inflight,
            frame_limits,
            Duration::from_secs(5),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();

        let result = outcome.await.unwrap().expect("handle_connection ok");
        match result {
            ConnectionOutcome::Job { job, idempotent } => {
                assert!(!idempotent);
                assert_eq!(job.size_bytes as usize, pdf.len());
                assert_eq!(job.printer, "default");
                assert_eq!(job.status, JobStatus::Queued);
                assert_eq!(job.content_type.as_deref(), Some("application/pdf"));
                let stored = tokio::fs::read(&job.file_path).await.unwrap();
                assert_eq!(stored, pdf);
            }
            other => panic!("expected Job outcome, got {other:?}"),
        }

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// PrintTicket fields on the wire frame land in `metadata.json` so
    /// downstream tooling can see what the user picked at print time
    /// (paper size / orientation / copies / color / duplex). Regression
    /// guard for P3-9.
    #[tokio::test]
    async fn handle_connection_persists_print_ticket_fields_into_metadata() {
        use crate::storage;

        let (root, config, jobs) = build_test_env("ticket-meta").await;

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","job_name":"ticket-meta","paper_size_mm":[215.9,279.4],"orientation":"landscape","copies":3,"color_mode":"color","duplex":"none"}}"#,
            Uuid::new_v4()
        );
        let pdf = b"%PDF-1.7\n... ticket meta body ...\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let inflight = Arc::new(Semaphore::new(4));
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            inflight,
            frame_limits,
            Duration::from_secs(5),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();

        let result = outcome.await.unwrap().expect("handle_connection ok");
        let job_id = match result {
            ConnectionOutcome::Job { job, .. } => job.id,
            other => panic!("expected Job outcome, got {other:?}"),
        };

        let storage_root = std::path::PathBuf::from(&config.storage.path);
        let meta_path = storage::job_dir(&storage_root, &job_id).join("metadata.json");
        let raw = tokio::fs::read_to_string(&meta_path)
            .await
            .expect("metadata.json present");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("metadata is json");
        assert_eq!(
            value["ticket_paper_size_mm"],
            serde_json::json!([215.9, 279.4])
        );
        assert_eq!(value["ticket_orientation"], "landscape");
        assert_eq!(value["ticket_copies"], 3);
        assert_eq!(value["ticket_color_mode"], "color");
        assert_eq!(value["ticket_duplex"], "none");

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Frames without PrintTicket fields stay backwards compatible —
    /// `metadata.json` carries no `ticket_*` keys at all (we use
    /// `skip_serializing_if = Option::is_none`).
    #[tokio::test]
    async fn handle_connection_omits_ticket_keys_when_absent() {
        use crate::storage;

        let (root, config, jobs) = build_test_env("ticket-absent").await;

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","job_name":"no-ticket"}}"#,
            Uuid::new_v4()
        );
        let pdf = b"%PDF-1.7\nbody\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(4 * 1024);
        let inflight = Arc::new(Semaphore::new(2));
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            inflight,
            frame_limits,
            Duration::from_secs(5),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();

        let result = outcome.await.unwrap().expect("handle_connection ok");
        let job_id = match result {
            ConnectionOutcome::Job { job, .. } => job.id,
            other => panic!("expected Job outcome, got {other:?}"),
        };

        let storage_root = std::path::PathBuf::from(&config.storage.path);
        let meta_path = storage::job_dir(&storage_root, &job_id).join("metadata.json");
        let raw = tokio::fs::read_to_string(&meta_path)
            .await
            .expect("metadata.json present");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("metadata is json");
        assert!(value.get("ticket_paper_size_mm").is_none());
        assert!(value.get("ticket_orientation").is_none());
        assert!(value.get("ticket_copies").is_none());

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn handle_connection_returns_aborted_outcome() {
        let (root, config, jobs) = build_test_env("abort-frame").await;

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","extra":{{"reason":"mock-abort"}}}}"#,
            Uuid::new_v4()
        );
        let frame_bytes = encode_frame(&ticket_json, &[], FrameFlags::ABORT);

        let (mut writer, reader) = tokio::io::duplex(4 * 1024);
        let inflight = Arc::new(Semaphore::new(4));
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            inflight.clone(),
            frame_limits,
            Duration::from_secs(5),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();

        let result = outcome.await.unwrap().expect("abort path ok");
        match result {
            ConnectionOutcome::Aborted { reason } => {
                assert_eq!(reason, "mock-abort");
            }
            other => panic!("expected Aborted, got {other:?}"),
        }
        // Permit must NOT have been taken on the abort path.
        assert_eq!(inflight.available_permits(), 4);

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn handle_connection_rejects_truncated_frame_and_cleans_tmp() {
        let (root, config, jobs) = build_test_env("truncated-frame").await;

        let ticket_json = format!(r#"{{"version":1,"job_uuid":"{}"}}"#, Uuid::new_v4());
        let pdf = b"%PDF-1.7\nbody";
        let mut frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());
        // Drop the trailer to force a truncation error.
        frame_bytes.truncate(frame_bytes.len() - 4);

        let (mut writer, reader) = tokio::io::duplex(4 * 1024);
        let inflight = Arc::new(Semaphore::new(2));
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            inflight.clone(),
            frame_limits,
            Duration::from_secs(2),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();

        let err = outcome
            .await
            .unwrap()
            .expect_err("truncated frame must error");
        // Should be a frame io error or idle timeout depending on platform.
        // Either way, no job should exist and tmp should be cleaned.
        let _ = err;

        // tmp directory should not contain any leftover .upload files for the test.
        let tmp_dir = PathBuf::from(&config.storage.path).join("tmp");
        if tmp_dir.exists() {
            let mut entries = tokio::fs::read_dir(&tmp_dir).await.unwrap();
            while let Some(entry) = entries.next_entry().await.unwrap() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                assert!(
                    !name_str.ends_with(".upload"),
                    "tmp upload was not cleaned up: {name_str}"
                );
            }
        }

        // Permit released after error.
        assert_eq!(inflight.available_permits(), 2);

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Real-Named-Pipe round trip: spawns the acceptor with a unique pipe
    /// name, opens the pipe as a client (matching what
    /// `printdog-filter`'s `PipeClient::connect` does), writes a wire-v1
    /// frame, and verifies a job lands in the SQLite DB.
    ///
    /// This covers things `tokio::io::duplex` cannot:
    /// - `ServerOptions::first_pipe_instance(true)` semantics
    /// - default Windows pipe ACL letting the same user connect
    /// - `OpenOptions::open` against a real named pipe
    /// - `ERROR_PIPE_BUSY` retry path (indirectly — same user, same
    ///   process, so we should not actually hit it, but the connect
    ///   succeeds via the same code path filter uses)
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn real_named_pipe_round_trip_persists_job() {
        use crate::worker::QueueSignal;
        use std::time::Duration;
        use tokio::time::sleep;

        let unique = Uuid::new_v4().simple().to_string();
        let pipe_prefix = format!(r"\\.\pipe\printdog\itest\{unique}");
        let pipe_path = format!("{pipe_prefix}\\v1");

        let label = format!("real-pipe-{unique}");
        let (root, config, jobs) = build_test_env_with_pipe(&label, Some(&pipe_prefix)).await;
        let limits = LimitGuards::from_config(&config.limits);
        let queue_signal = QueueSignal::new();

        // Re-open the DB on a separate handle so the test can poll for the
        // job without going through JobService.
        let db_for_query = Db::open(std::path::Path::new(&config.database.path)).unwrap();

        let acceptor = spawn(config.clone(), jobs, limits, queue_signal);

        // Give the acceptor a moment to create the first pipe instance.
        // The acceptor logs `pipe acceptor starting` synchronously before
        // the first `ServerOptions::create`, so a short sleep is enough.
        sleep(Duration::from_millis(150)).await;

        let pdf = b"%PDF-1.7\n... real pipe round trip ...\n%%EOF";
        let ticket = format!(
            r#"{{"version":1,"job_uuid":"{}","job_name":"real-pipe-itest"}}"#,
            Uuid::new_v4()
        );
        let frame = encode_frame(&ticket, pdf, FrameFlags::empty());

        // Writing to a Windows named pipe is blocking; do it on a blocking
        // task so the runtime is free to drive the acceptor concurrently.
        let pipe_path_for_write = pipe_path.clone();
        let frame_clone = frame.clone();
        let write_result = tokio::task::spawn_blocking(move || {
            use std::fs::OpenOptions;
            use std::io::Write;
            // Tiny retry loop in case the acceptor is slower than 150ms.
            let mut last_err = None;
            for _ in 0..20 {
                match OpenOptions::new()
                    .write(true)
                    .read(false)
                    .open(&pipe_path_for_write)
                {
                    Ok(mut f) => {
                        f.write_all(&frame_clone)?;
                        f.flush()?;
                        return Ok::<(), std::io::Error>(());
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            Err(last_err.unwrap())
        })
        .await
        .expect("write task panicked");
        write_result.expect("pipe write must succeed");

        // Wait until the daemon ingests the job.
        let pdf_len = pdf.len() as i64;
        let job = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let listing = db_for_query.list_jobs(None, 50).unwrap_or_default();
                if let Some(j) = listing.into_iter().find(|j| j.size_bytes == pdf_len) {
                    break j;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("job not visible within 5s");

        assert_eq!(job.size_bytes, pdf_len);
        assert_eq!(job.printer, "default");
        assert_eq!(
            job.status,
            JobStatus::Queued,
            "real pipe path must reach Queued (status was {:?})",
            job.status
        );
        let stored = tokio::fs::read(&job.file_path).await.unwrap();
        assert_eq!(stored, pdf);

        acceptor.abort();
        // Give the abort a moment to release the pipe handle so cleanup
        // doesn't race with the listening server's drop.
        sleep(Duration::from_millis(50)).await;
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Strict-ACL regression: build a pipe instance with the v4 DACL
    /// (LocalSystem + LocalService + Admins + current user) and prove
    /// that the *same* user this test runs as can still open it.
    ///
    /// This is the unit-test counterpart to risk R5: if the DACL was
    /// missing the current-user ACE we'd lock ourselves out and this
    /// test would fail with `ERROR_ACCESS_DENIED`. Cross-user
    /// (LocalService) verification needs admin and is documented as a
    /// manual P1-E4 step in `docs/V4_DRIVER_PLAN.md`.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn strict_acl_pipe_accepts_same_user_connection() {
        use super::super::acl::build_v4_pipe_security;
        use std::time::Duration;
        use tokio::time::sleep;

        let unique = Uuid::new_v4().simple().to_string();
        let pipe_path = format!(r"\\.\pipe\printdog\acl-itest\{unique}");

        let security = build_v4_pipe_security().expect("strict pipe ACL must build");
        let server = create_pipe_instance(&pipe_path, 4usize, true, Some(&security))
            .expect("strict-ACL pipe must be creatable");

        // Drive the server's connect on a task so we can drive the
        // client concurrently from the test body.
        let server_task = tokio::spawn(async move {
            // Need server mutable to call AsyncReadExt::read after connect.
            let mut server = server;
            server.connect().await.expect("server connect must succeed");
            // Read whatever the client wrote so the pipe completes a
            // full round trip. ACCESS_DENIED on the client surfaces
            // before any bytes flow, but reading also catches any DACL
            // shaping mistakes that would let connect succeed yet block
            // the data path.
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 16];
            let n = server.read(&mut buf).await.expect("server read");
            buf[..n].to_vec()
        });

        // Tiny grace period before the client tries to open.
        sleep(Duration::from_millis(50)).await;

        let pipe_path_for_write = pipe_path.clone();
        let payload = b"acl-ok\n".to_vec();
        let payload_for_write = payload.clone();
        let write_result = tokio::task::spawn_blocking(move || {
            use std::fs::OpenOptions;
            use std::io::Write;
            let mut last_err = None;
            for _ in 0..20 {
                match OpenOptions::new()
                    .write(true)
                    .read(false)
                    .open(&pipe_path_for_write)
                {
                    Ok(mut f) => {
                        f.write_all(&payload_for_write)?;
                        f.flush()?;
                        return Ok::<(), std::io::Error>(());
                    }
                    Err(e) => {
                        last_err = Some(e);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
            Err(last_err.unwrap())
        })
        .await
        .expect("write task panicked");

        write_result.expect(
            "same-user connect against strict DACL must succeed; if this fails with \
             ACCESS_DENIED the current-user ACE is missing from the DACL",
        );

        let received = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("server task did not complete within 2s")
            .expect("server task panicked");
        assert_eq!(received, payload);
    }
}
