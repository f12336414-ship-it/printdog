//! Windows Named Pipe acceptor for the v4 Render Filter.
//!
//! Single pipe name, fixed multi-instance listener pool. Each accepted
//! connection becomes one pending job. Backpressure is enforced via
//! `LimitGuards`:
//!
//! - `pipe_accepts`: caps the total number of waiting + connected pipe
//!   instances. New filter clients block at `CreateFile` until a slot frees,
//!   instead of overwhelming the daemon.
//! Job ingestion uses the shared `JobService` upload limiter after a full
//! frame is validated, so every source is capped at the same interface.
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
use crate::services::{CaptureJobInput, JobService, JobServiceError, PendingJobUpload};
use crate::worker::QueueSignal;
use crate::{perf, storage};
use printdog_wire::frame::{
    FrameError, FrameFlags, FrameHeader, FrameLimits, discard_ticket, read_header, read_pdf_into,
    read_ticket, read_trailer,
};
use printdog_wire::ticket::{PrintTicket, TicketError};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{
    Arc, Mutex as StdMutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, OwnedSemaphorePermit};
use tokio::task::JoinSet;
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
        // Supervised retry. Why: previously any error from create_pipe_instance
        // or a closed semaphore would propagate `?` out of `run`, ending this
        // task forever. The daemon process kept running but accepted no new
        // filter connections, so the Spooler queue jammed in Error/Retained
        // state with no way to recover except a process restart.
        let initial_backoff = Duration::from_millis(500);
        let max_backoff = Duration::from_secs(30);
        // Treat a `run` that survived this long as "healthy"; resetting backoff
        // after that means a quiet 8-hour daemon doesn't pay a 30s reconnect
        // delay for its next transient blip.
        let healthy_threshold = Duration::from_secs(60);
        let mut backoff = initial_backoff;
        loop {
            let run_started = Instant::now();
            match run(
                config.clone(),
                jobs.clone(),
                limits.clone(),
                queue_signal.clone(),
            )
            .await
            {
                Ok(()) => {
                    tracing::info!("pipe acceptor exited normally");
                    break;
                }
                Err(err) => {
                    if run_started.elapsed() >= healthy_threshold {
                        backoff = initial_backoff;
                    }
                    tracing::error!(
                        error = %err,
                        backoff_ms = backoff.as_millis() as u64,
                        "pipe acceptor crashed; restarting"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(max_backoff);
                }
            }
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
    // can back every server instance 鈥?we just need to keep it alive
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

    let ctx = PipeListenerContext {
        pipe_name: Arc::from(pipe_name.into_boxed_str()),
        max_instances,
        config,
        jobs,
        limits,
        queue_signal,
        frame_limits,
        idle_timeout,
        security: Arc::new(security),
        next_sequence: Arc::new(AtomicU64::new(1)),
    };

    // Create the first instance before any other slot so
    // first_pipe_instance(true) reliably enforces daemon uniqueness. Once it
    // exists, the rest of the pool can be brought up with first=false.
    let initial = create_listener_instance(&ctx, 0, true).await?;

    let mut listeners = JoinSet::new();
    listeners.spawn(pipe_listener_loop(ctx.clone(), 0, Some(initial)));
    for slot_index in 1..max_instances {
        listeners.spawn(pipe_listener_loop(ctx.clone(), slot_index, None));
    }
    tracing::info!(
        pipe_name = %ctx.pipe_name,
        listener_slots = max_instances,
        "pipe listener pool ready"
    );

    match listeners.join_next().await {
        Some(Ok(Ok(()))) => Err(io::Error::other("pipe listener exited unexpectedly")),
        Some(Ok(Err(err))) => Err(err),
        Some(Err(err)) => Err(io::Error::other(format!(
            "pipe listener task failed: {err}"
        ))),
        None => Ok(()),
    }
}

#[derive(Clone)]
struct PipeListenerContext {
    pipe_name: Arc<str>,
    max_instances: usize,
    config: Arc<Config>,
    jobs: JobService,
    limits: LimitGuards,
    queue_signal: QueueSignal,
    frame_limits: Arc<FrameLimits>,
    idle_timeout: Duration,
    security: Arc<Option<PipeSecurity>>,
    next_sequence: Arc<AtomicU64>,
}

async fn create_listener_instance(
    ctx: &PipeListenerContext,
    slot_index: usize,
    first: bool,
) -> io::Result<(NamedPipeServer, OwnedSemaphorePermit)> {
    loop {
        let accept_permit = ctx
            .limits
            .pipe_accepts
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;

        match create_pipe_instance(
            ctx.pipe_name.as_ref(),
            ctx.max_instances,
            first,
            ctx.security.as_ref().as_ref(),
        ) {
            Ok(server) => return Ok((server, accept_permit)),
            Err(err) => {
                // Transient Windows errors (ERROR_PIPE_BUSY,
                // ERROR_INSTANCE_NOT_AVAILABLE during a burst, etc.) must not
                // kill the acceptor. Keep the slot alive and retry.
                tracing::warn!(
                    error = %err,
                    listener_slot = slot_index + 1,
                    first_pipe_instance = first,
                    "create_pipe_instance failed; retrying after backoff"
                );
                drop(accept_permit);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

async fn pipe_listener_loop(
    ctx: PipeListenerContext,
    slot_index: usize,
    initial: Option<(NamedPipeServer, OwnedSemaphorePermit)>,
) -> io::Result<()> {
    let mut next_instance = initial;
    loop {
        let (server, accept_permit) = if let Some(instance) = next_instance.take() {
            instance
        } else {
            create_listener_instance(&ctx, slot_index, false).await?
        };

        let pipe_instance_sequence = ctx.next_sequence.fetch_add(1, Ordering::Relaxed);
        let pipe_wait_started = Instant::now();
        tracing::info!(
            pipe_name = %ctx.pipe_name,
            listener_slot = slot_index + 1,
            pipe_instance_sequence,
            max_instances = ctx.max_instances,
            "pipe instance ready; waiting for filter connection"
        );

        // Block until a filter connects. Cancellation here means the acceptor
        // is being dropped on shutdown; the task is then aborted by JoinSet.
        if let Err(err) = server.connect().await {
            tracing::warn!(
                error = %err,
                listener_slot = slot_index + 1,
                pipe_instance_sequence,
                wait_ms = perf::elapsed_ms(pipe_wait_started),
                "pipe wait for filter connection failed"
            );
            drop(accept_permit);
            continue;
        }

        let filter_wait_ms = perf::elapsed_ms(pipe_wait_started);
        tracing::info!(
            listener_slot = slot_index + 1,
            pipe_instance_sequence,
            filter_wait_ms,
            "filter connected to pipe instance"
        );

        let connection_id = uuid::Uuid::new_v4();
        let config = ctx.config.clone();
        let jobs = ctx.jobs.clone();
        let frame_limits = ctx.frame_limits.clone();
        let queue_signal = ctx.queue_signal.clone();
        let idle_timeout = ctx.idle_timeout;
        tokio::spawn(async move {
            let started = Instant::now();
            let outcome = handle_connection(
                connection_id,
                server,
                config,
                jobs,
                frame_limits,
                idle_timeout,
            )
            .await;

            // Keep connection handling isolated from the listener task. A
            // panic or slow database operation for one job must not remove a
            // listener slot and eventually make the pipe name disappear.
            drop(accept_permit);
            log_connection_outcome(
                outcome,
                connection_id,
                pipe_instance_sequence,
                started,
                &queue_signal,
            );
        });
    }
}

fn log_connection_outcome(
    outcome: Result<ConnectionOutcome, AcceptorError>,
    connection_id: uuid::Uuid,
    pipe_instance_sequence: u64,
    started: Instant,
    queue_signal: &QueueSignal,
) {
    match outcome {
        Ok(ConnectionOutcome::Job { job, idempotent }) => {
            if !idempotent {
                queue_signal.notify_job_available();
            }
            tracing::info!(
                target: "printdog::perf",
                connection_id = %connection_id,
                pipe_instance_sequence,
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
                pipe_instance_sequence,
                reason = %reason,
                duration_ms = perf::elapsed_ms(started),
                "pipe job aborted by filter"
            );
        }
        Ok(ConnectionOutcome::Logged) => {
            tracing::info!(
                target: "printdog::perf",
                connection_id = %connection_id,
                pipe_instance_sequence,
                duration_ms = perf::elapsed_ms(started),
                "perf pipe.log"
            );
        }
        Err(err) => {
            tracing::warn!(
                connection_id = %connection_id,
                pipe_instance_sequence,
                error = %err,
                duration_ms = perf::elapsed_ms(started),
                "pipe connection failed"
            );
        }
    }
}

/// Create a single pipe instance, applying the strict DACL when
/// `security` is `Some`. We always go through
/// `create_with_security_attributes_raw` in the strict path because
/// tokio 1.52's `ServerOptions` does not expose a `security_descriptor()`
/// builder method 鈥?that helper is the supported entry point for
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
    Logged,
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

    if header.flags.contains(FrameFlags::LOG) {
        with_idle_timeout(
            idle_timeout,
            discard_ticket(&mut reader, &header, &frame_limits),
        )
        .await?;
        with_idle_timeout(idle_timeout, read_trailer(&mut reader)).await?;
        return Ok(ConnectionOutcome::Logged);
    }

    let ticket_json = with_idle_timeout(
        idle_timeout,
        read_ticket(&mut reader, &header, &frame_limits),
    )
    .await?;
    let ticket = PrintTicket::parse(&ticket_json)?;

    let printer_target = config.pipe.target_printer.clone();
    let job_name = ticket.effective_job_name();

    // Capture-only mode: when `[capture].pdf_dir` is set, write the PDF
    // straight to the business directory and record a `completed` job. No
    // internal storage, no worker, no downstream print.
    if let Some(pdf_dir) = config.capture_pdf_dir() {
        return write_capture_pdf(
            connection_id,
            &mut reader,
            &header,
            &frame_limits,
            idle_timeout,
            &jobs,
            pdf_dir,
            &ticket,
            &job_name,
            printer_target,
        )
        .await;
    }

    let input_filename = sanitize_pdf_filename(&ticket.job_uuid, &job_name);
    let mut upload: PendingJobUpload = jobs.new_document_upload(None, input_filename.clone(), true);
    upload.printer = Some(printer_target);
    upload.name = Some(job_name);
    upload.original_filename = Some(input_filename);
    upload.content_type = Some("application/pdf".to_string());
    // PrintTicket selections 鈥?preserved into metadata.json so callers can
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
    let copied = match with_idle_timeout(
        idle_timeout,
        read_pdf_into(&mut reader, header.pdf_len, &mut tmp_file, &frame_limits),
    )
    .await
    {
        Ok(copied) => copied,
        Err(err) => {
            drop(tmp_file);
            storage::remove_file_if_exists(&upload.tmp_path).await;
            return Err(err);
        }
    };
    if let Err(err) = tmp_file.flush().await {
        drop(tmp_file);
        storage::remove_file_if_exists(&upload.tmp_path).await;
        return Err(AcceptorError::Io(err));
    }
    let pdf_ms = perf::elapsed_ms(pdf_started);

    if let Err(err) = with_idle_timeout(idle_timeout, read_trailer(&mut reader)).await {
        // Trailer is the daemon's only defense against silent truncation.
        // Drop the partial tmp file so JobService never sees it.
        drop(tmp_file);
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
        pdf_copy_ms = pdf_ms,
        "perf pipe.read_frame"
    );

    let outcome = jobs.create_job(upload).await?;
    Ok(ConnectionOutcome::Job {
        job: outcome.job,
        idempotent: outcome.idempotent,
    })
}

/// Capture-only write path: stream the PDF into a same-directory temp file in
/// `pdf_dir`, hash it, record the file it is about to replace, atomically
/// rename into place, and persist a `completed` capture job. Any failure
/// deletes the temp file and leaves any existing destination PDF untouched.
#[allow(clippy::too_many_arguments)]
async fn write_capture_pdf<R>(
    connection_id: uuid::Uuid,
    reader: &mut R,
    header: &FrameHeader,
    frame_limits: &FrameLimits,
    idle_timeout: Duration,
    jobs: &JobService,
    pdf_dir: &str,
    ticket: &PrintTicket,
    job_name: &str,
    printer_target: String,
) -> Result<ConnectionOutcome, AcceptorError>
where
    R: AsyncRead + Unpin,
{
    let job_id = storage::new_job_id();
    let filename = capture_pdf_filename(job_name, &job_id);
    let stem = filename.strip_suffix(".pdf").unwrap_or(&filename);
    let dir = Path::new(pdf_dir);
    let dst = dir.join(&filename);
    let tmp = storage::capture_tmp_path(dir, &job_id, stem);

    tokio::fs::create_dir_all(dir).await?;

    // Same output name means intentional overwrite; serialize the whole
    // capture so older same-name jobs cannot publish after newer ones.
    let _output_guard = capture_output_guard(&dst).await;

    let tmp_file = File::create(&tmp).await?;
    let mut hashing_file = HashingWriter::new(tmp_file);
    let pdf_started = Instant::now();
    let copied = match with_idle_timeout(
        idle_timeout,
        read_pdf_into(reader, header.pdf_len, &mut hashing_file, frame_limits),
    )
    .await
    {
        Ok(copied) => copied,
        Err(err) => {
            drop(hashing_file);
            storage::remove_file_if_exists(&tmp).await;
            return Err(err);
        }
    };
    if let Err(err) = hashing_file.flush().await {
        drop(hashing_file);
        storage::remove_file_if_exists(&tmp).await;
        return Err(AcceptorError::Io(err));
    }
    let output_sha256 = hashing_file.finalize_hex();
    let pdf_ms = perf::elapsed_ms(pdf_started);

    if let Err(err) = with_idle_timeout(idle_timeout, read_trailer(reader)).await {
        // Truncation: drop the half-written temp, never touch the live PDF.
        storage::remove_file_if_exists(&tmp).await;
        return Err(err);
    }

    if copied == 0 {
        storage::remove_file_if_exists(&tmp).await;
        return Err(AcceptorError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture PDF was empty",
        )));
    }

    if !pdf_starts_with_header(&tmp).await {
        storage::remove_file_if_exists(&tmp).await;
        return Err(AcceptorError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "capture payload is not a PDF",
        )));
    }

    // Record what we are about to overwrite (best-effort) before the rename.
    let previous = read_previous_output(&dst).await;

    // Atomic replace. On Windows std `rename` maps to MoveFileEx with
    // REPLACE_EXISTING, so same-name overwrite is atomic.
    if let Err(err) = tokio::fs::rename(&tmp, &dst).await {
        storage::remove_file_if_exists(&tmp).await;
        return Err(AcceptorError::Io(err));
    }

    let job = jobs
        .create_completed_capture_job(CaptureJobInput {
            job_id: job_id.clone(),
            name: Some(job_name.to_string()),
            printer: printer_target,
            size_bytes: copied as i64,
            output_path: dst.to_string_lossy().to_string(),
            output_filename: filename,
            output_sha256,
            previous_output_exists: previous.is_some(),
            previous_output_size_bytes: previous.as_ref().map(|p| p.size_bytes),
            previous_output_sha256: previous.as_ref().map(|p| p.sha256.clone()),
            previous_output_modified_at: previous.and_then(|p| p.modified_at),
            source_job_name: ticket.job_name.clone(),
            source_document_name: ticket.document_name.clone(),
            webhook_url: None,
        })
        .await?;

    tracing::info!(
        target: "printdog::perf",
        connection_id = %connection_id,
        job_id = %job.id,
        mode = "capture",
        ticket_bytes = header.ticket_len as u64,
        pdf_bytes = copied,
        pdf_copy_ms = pdf_ms,
        output = %dst.display(),
        overwrote = job.previous_output_exists.unwrap_or(false),
        "perf pipe.capture"
    );

    Ok(ConnectionOutcome::Job {
        job,
        idempotent: false,
    })
}

/// Capture-mode output filename: normalize the ticket's effective job name
/// (its document name) into a safe `<stem>.pdf`, falling back to a
/// job-id-derived stem. Same normalization as the rest of capture.
fn capture_pdf_filename(job_name: &str, job_id: &str) -> String {
    let stem =
        sanitize_capture_pdf_stem(job_name).unwrap_or_else(|| fallback_capture_pdf_stem(job_id));
    format!("{stem}.pdf")
}

struct PreviousOutput {
    size_bytes: i64,
    sha256: String,
    modified_at: Option<String>,
}

/// Stat + hash the destination file before a capture overwrite so the DB row
/// can record what was replaced. `None` when there is no existing file.
async fn read_previous_output(dst: &Path) -> Option<PreviousOutput> {
    let metadata = tokio::fs::metadata(dst).await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let sha256 = storage::sha256_file(dst).await.ok()?;
    let modified_at = metadata
        .modified()
        .ok()
        .map(|t| crate::models::format_time(t.into()));
    Some(PreviousOutput {
        size_bytes: metadata.len() as i64,
        sha256,
        modified_at,
    })
}

type CaptureOutputLock = Arc<AsyncMutex<()>>;

struct CaptureOutputGuard {
    key: String,
    lock: CaptureOutputLock,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Drop for CaptureOutputGuard {
    fn drop(&mut self) {
        drop(self.guard.take());
        let locks = capture_output_locks();
        let mut locks = locks.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(current) = locks.get(&self.key)
            && Arc::ptr_eq(current, &self.lock)
            && Arc::strong_count(&self.lock) == 2
        {
            locks.remove(&self.key);
        }
    }
}

async fn capture_output_guard(path: &Path) -> CaptureOutputGuard {
    let key = capture_output_lock_key(path);
    let lock = {
        let locks = capture_output_locks();
        let mut locks = locks.lock().unwrap_or_else(|err| err.into_inner());
        locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    };
    let guard = lock.clone().lock_owned().await;
    CaptureOutputGuard {
        key,
        lock,
        guard: Some(guard),
    }
}

fn capture_output_locks() -> &'static StdMutex<HashMap<String, CaptureOutputLock>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, CaptureOutputLock>>> = OnceLock::new();
    LOCKS.get_or_init(|| StdMutex::new(HashMap::new()))
}

#[cfg(test)]
fn capture_output_lock_present(path: &Path) -> bool {
    let key = capture_output_lock_key(path);
    let locks = capture_output_locks();
    let locks = locks.lock().unwrap_or_else(|err| err.into_inner());
    locks.contains_key(&key)
}

fn capture_output_lock_key(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        PathBuf::from(path)
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| PathBuf::from(path))
    };
    let key = absolute.to_string_lossy().replace('/', "\\");
    #[cfg(windows)]
    {
        key.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        key
    }
}

struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W> HashingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finalize_hex(self) -> String {
        let digest = self.hasher.finalize();
        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }
}

impl<W> AsyncWrite for HashingWriter<W>
where
    W: AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match Pin::new(&mut self.inner).poll_write(cx, buf) {
            Poll::Ready(Ok(written)) => {
                self.hasher.update(&buf[..written]);
                Poll::Ready(Ok(written))
            }
            other => other,
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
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

fn sanitize_capture_pdf_stem(name: &str) -> Option<String> {
    let leaf = name.trim().rsplit('\\').next().unwrap_or(name).trim();
    let title = strip_pdf_suffix(leaf);
    let (source_name, from_window_title) = strip_window_app_suffix(title);
    let source_stem = strip_source_extension(source_name, from_window_title);
    let mut out = String::with_capacity(source_stem.len());
    for ch in source_stem.chars() {
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push('_'),
            c if c.is_control() => out.push('_'),
            c => out.push(c),
        }
    }
    let trimmed = out.trim().trim_end_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        None
    } else if is_windows_reserved_device_name(trimmed) {
        Some(format!("_{trimmed}"))
    } else {
        Some(trimmed.to_string())
    }
}

fn strip_pdf_suffix(name: &str) -> &str {
    let trimmed = name.trim();
    if trimmed.to_ascii_lowercase().ends_with(".pdf") {
        trimmed[..trimmed.len() - 4].trim()
    } else {
        trimmed
    }
}

fn strip_window_app_suffix(title: &str) -> (&str, bool) {
    if let Some((left, _app)) = title.rsplit_once(" - ") {
        let left = left.trim();
        if looks_like_filename(left) {
            return (left, true);
        }
    }
    (title, false)
}

fn strip_source_extension(name: &str, aggressive: bool) -> &str {
    let trimmed = name.trim();
    let Some((base, ext)) = trimmed.rsplit_once('.') else {
        return trimmed;
    };
    let base = base.trim_end();
    if base.is_empty() {
        return trimmed;
    }
    if is_known_source_extension(ext) || (aggressive && is_likely_extension(ext)) {
        base
    } else {
        trimmed
    }
}

fn looks_like_filename(value: &str) -> bool {
    let Some((base, ext)) = value.rsplit_once('.') else {
        return false;
    };
    !base.trim().is_empty() && is_likely_extension(ext)
}

fn is_likely_extension(ext: &str) -> bool {
    let ext = ext.trim();
    !ext.is_empty()
        && ext.len() <= 10
        && ext
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_known_source_extension(ext: &str) -> bool {
    matches!(
        ext.trim().to_ascii_lowercase().as_str(),
        "txt"
            | "log"
            | "csv"
            | "rtf"
            | "doc"
            | "docx"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "pdf"
            | "xps"
            | "oxps"
            | "html"
            | "htm"
            | "xml"
            | "jpg"
            | "jpeg"
            | "png"
            | "bmp"
            | "tif"
            | "tiff"
    )
}

fn fallback_capture_pdf_stem(job_id: &str) -> String {
    let id8 = job_id.split('-').next().unwrap_or(job_id);
    format!("printdog-{id8}")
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
        avoid_windows_reserved_filename(base)
    } else {
        avoid_windows_reserved_filename(format!("{base}.pdf"))
    }
}

fn avoid_windows_reserved_filename(name: String) -> String {
    let stem = name.split('.').next().unwrap_or(&name);
    if is_windows_reserved_device_name(stem) {
        format!("_{name}")
    } else {
        name
    }
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let stem = stem.trim().trim_end_matches(|ch| ch == '.' || ch == ' ');
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || windows_reserved_numbered_device(&upper, "COM")
        || windows_reserved_numbered_device(&upper, "LPT")
}

fn windows_reserved_numbered_device(value: &str, prefix: &str) -> bool {
    let Some(suffix) = value.strip_prefix(prefix) else {
        return false;
    };
    suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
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
        let name = sanitize_pdf_filename("u", "Invoice / 042: customer");
        assert_eq!(name, "Invoice___042__customer.pdf");
    }
    #[test]
    fn sanitize_filename_preserves_existing_extension() {
        let name = sanitize_pdf_filename("u", "doc.PDF");
        assert_eq!(name, "doc.PDF");
    }

    #[test]
    fn sanitize_filename_prefixes_windows_reserved_devices() {
        assert_eq!(sanitize_pdf_filename("u", "NUL"), "_NUL.pdf");
        assert_eq!(sanitize_pdf_filename("u", "COM1.pdf"), "_COM1.pdf");
        assert_eq!(sanitize_capture_pdf_stem("LPT9").as_deref(), Some("_LPT9"));
        assert_eq!(
            sanitize_capture_pdf_stem("NUL.txt").as_deref(),
            Some("_NUL")
        );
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
    fn capture_filename_preserves_readable_document_name() {
        assert_eq!(
            sanitize_capture_pdf_stem("1111.txt - notes.pdf").as_deref(),
            Some("1111")
        );
        assert_eq!(
            sanitize_capture_pdf_stem("1111.txt - notes").as_deref(),
            Some("1111")
        );
        assert_eq!(
            sanitize_capture_pdf_stem("report.docx - Word").as_deref(),
            Some("report")
        );
        assert_eq!(
            sanitize_capture_pdf_stem("1111.txt").as_deref(),
            Some("1111")
        );
        assert_eq!(
            sanitize_capture_pdf_stem("Invoice / 042: customer").as_deref(),
            Some("Invoice _ 042_ customer")
        );
    }

    #[tokio::test]
    async fn capture_output_lock_is_removed_after_last_guard_drops() {
        let path = test_root("capture-lock").join("customer-a.pdf");

        {
            let _guard = capture_output_guard(&path).await;
            assert!(capture_output_lock_present(&path));
        }

        assert!(!capture_output_lock_present(&path));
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

    #[cfg(windows)]
    fn write_vendor_pipe_frame(
        pipe_path: &str,
        frame: &[u8],
        chunk_size: usize,
        prewrite_delay: Duration,
    ) -> std::io::Result<u32> {
        use std::fs::OpenOptions;
        use std::io::Write;

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut attempts = 0u32;
        let mut client = loop {
            attempts = attempts.saturating_add(1);
            match OpenOptions::new().write(true).read(false).open(pipe_path) {
                Ok(client) => break client,
                Err(err) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                    let _ = err;
                }
                Err(err) => return Err(err),
            }
        };

        if !prewrite_delay.is_zero() {
            std::thread::sleep(prewrite_delay);
        }
        for chunk in frame.chunks(chunk_size.max(1)) {
            client.write_all(chunk)?;
            if chunk_size <= 128 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        client.flush()?;
        Ok(attempts)
    }

    fn test_jobs(db: Db, config: Arc<Config>) -> JobService {
        let limits = LimitGuards::from_config(&config.limits);
        JobService::new(db, config, limits)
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
        build_test_env_with_pipe_and_accepts(label, pipe_prefix, None).await
    }

    async fn build_test_env_with_pipe_and_accepts(
        label: &str,
        pipe_prefix: Option<&str>,
        max_concurrent_pipe_accepts: Option<usize>,
    ) -> (PathBuf, Arc<Config>, JobService) {
        let root = test_root(label);
        let storage_root = root.join("files");
        let db_path = root.join("printdog.redb");
        tokio::fs::create_dir_all(&storage_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.pipe.target_printer = "default".to_string();
        if let Some(prefix) = pipe_prefix {
            config.pipe.enabled = true;
            config.pipe.name_prefix = prefix.to_string();
        }
        if let Some(max_accepts) = max_concurrent_pipe_accepts {
            config.limits.max_concurrent_pipe_accepts = max_accepts;
        }
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = test_jobs(db, config.clone());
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
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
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

    /// Capture-only mode: with `[capture].pdf_dir` set, the PDF is written
    /// straight to the business directory as a flat, source-named file, the
    /// job lands `completed` with `storage_mode = capture_pdf_dir` + a recorded
    /// sha256, and NO internal `jobs/<id>/` storage dir is created.
    #[tokio::test]
    async fn handle_connection_capture_writes_flat_pdf() {
        let root = test_root("capture-flat");
        let storage_root = root.join("files");
        let capture_root = root.join("flat-capture");
        let db_path = root.join("printdog.redb");
        tokio::fs::create_dir_all(&storage_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.capture.pdf_dir = Some(capture_root.to_string_lossy().to_string());
        config.pipe.target_printer = "default".to_string();
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = test_jobs(db, config.clone());

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","document_name":"1111.txt - notes"}}"#,
            Uuid::new_v4()
        );
        let pdf = b"%PDF-1.7\n... captured body ...\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            Arc::new(FrameLimits {
                max_ticket_bytes: 4 * 1024,
                max_pdf_bytes: 64 * 1024,
            }),
            Duration::from_secs(5),
        ));

        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        let job = match outcome.await.unwrap().expect("handle_connection ok") {
            ConnectionOutcome::Job { job, .. } => job,
            _ => panic!("expected job outcome"),
        };

        // Flat PDF written to the business dir with the normalized source name.
        let dst = capture_root.join("1111.pdf");
        assert_eq!(tokio::fs::read(&dst).await.unwrap(), pdf);

        // Job recorded as a completed capture job with a matching hash.
        assert_eq!(job.status, JobStatus::Completed);
        assert_eq!(job.storage_mode, "capture_pdf_dir");
        assert_eq!(job.output_filename.as_deref(), Some("1111.pdf"));
        assert_eq!(job.previous_output_exists, Some(false));
        let on_disk_hash = crate::storage::sha256_file(&dst).await.unwrap();
        assert_eq!(job.output_sha256.as_deref(), Some(on_disk_hash.as_str()));

        // No internal storage dir was created for this job.
        let internal = storage::job_dir(&storage_root, &job.id);
        assert!(!internal.exists(), "internal job dir should not exist");

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Same-name overwrite is allowed; the row records the replaced file's
    /// size + sha256 so the prior output is traceable.
    #[tokio::test]
    async fn handle_connection_capture_overwrite_records_previous() {
        let root = test_root("capture-overwrite");
        let storage_root = root.join("files");
        let capture_root = root.join("flat-capture");
        let db_path = root.join("printdog.redb");
        tokio::fs::create_dir_all(&capture_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        // Pre-existing file at the same destination.
        let dst = capture_root.join("1111.pdf");
        let old = b"%PDF-1.7\nOLD content\n%%EOF";
        tokio::fs::write(&dst, old).await.unwrap();
        let old_hash = crate::storage::sha256_file(&dst).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.capture.pdf_dir = Some(capture_root.to_string_lossy().to_string());
        config.pipe.target_printer = "default".to_string();
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = test_jobs(db, config.clone());

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","document_name":"1111.txt - notes"}}"#,
            Uuid::new_v4()
        );
        let new_pdf = b"%PDF-1.7\nNEW content is longer\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, new_pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            Arc::new(FrameLimits {
                max_ticket_bytes: 4 * 1024,
                max_pdf_bytes: 64 * 1024,
            }),
            Duration::from_secs(5),
        ));
        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        let job = match outcome.await.unwrap().expect("handle_connection ok") {
            ConnectionOutcome::Job { job, .. } => job,
            _ => panic!("expected job outcome"),
        };

        // Final file is the new content; previous file's stats are recorded.
        assert_eq!(tokio::fs::read(&dst).await.unwrap(), new_pdf);
        assert_eq!(job.previous_output_exists, Some(true));
        assert_eq!(job.previous_output_size_bytes, Some(old.len() as i64));
        assert_eq!(
            job.previous_output_sha256.as_deref(),
            Some(old_hash.as_str())
        );

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// A truncated frame in capture mode drops the temp file and leaves any
    /// existing destination PDF untouched.
    #[tokio::test]
    async fn handle_connection_capture_truncation_preserves_existing() {
        let root = test_root("capture-truncate");
        let storage_root = root.join("files");
        let capture_root = root.join("flat-capture");
        let db_path = root.join("printdog.redb");
        tokio::fs::create_dir_all(&capture_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        let dst = capture_root.join("1111.pdf");
        let good = b"%PDF-1.7\nGOOD existing\n%%EOF";
        tokio::fs::write(&dst, good).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.capture.pdf_dir = Some(capture_root.to_string_lossy().to_string());
        config.pipe.target_printer = "default".to_string();
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = test_jobs(db, config.clone());

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","document_name":"1111.txt - notes"}}"#,
            Uuid::new_v4()
        );
        let pdf = b"%PDF-1.7\ntruncated body\n%%EOF";
        let mut frame_bytes = encode_frame(&ticket_json, pdf, FrameFlags::empty());
        frame_bytes.truncate(frame_bytes.len() - 4); // drop the trailer

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            Arc::new(FrameLimits {
                max_ticket_bytes: 4 * 1024,
                max_pdf_bytes: 64 * 1024,
            }),
            Duration::from_secs(5),
        ));
        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        assert!(
            outcome.await.unwrap().is_err(),
            "truncated frame must error"
        );

        // Existing PDF untouched; no orphan temp left behind.
        assert_eq!(tokio::fs::read(&dst).await.unwrap(), good);
        let mut entries = tokio::fs::read_dir(&capture_root).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.ends_with(".tmp"),
                "capture temp file left behind: {name}"
            );
        }

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Capture-only mode still rejects non-PDF payloads. The internal queued
    /// path got this from JobService validation; capture mode bypasses that
    /// path, so the acceptor must protect the final business file itself.
    #[tokio::test]
    async fn handle_connection_capture_rejects_non_pdf_and_preserves_existing() {
        let root = test_root("capture-not-pdf");
        let storage_root = root.join("files");
        let capture_root = root.join("flat-capture");
        let db_path = root.join("printdog.redb");
        tokio::fs::create_dir_all(&capture_root).await.unwrap();
        crate::storage::ensure_layout(&storage_root).await.unwrap();

        let dst = capture_root.join("1111.pdf");
        let good = b"%PDF-1.7\nGOOD existing\n%%EOF";
        tokio::fs::write(&dst, good).await.unwrap();

        let mut config = Config::default();
        config.database.path = db_path.to_string_lossy().to_string();
        config.storage.path = storage_root.to_string_lossy().to_string();
        config.capture.pdf_dir = Some(capture_root.to_string_lossy().to_string());
        config.pipe.target_printer = "default".to_string();
        let config = Arc::new(config);

        let db = Db::open(&db_path).unwrap();
        db.seed_printers(&config.printers).unwrap();
        let jobs = test_jobs(db.clone(), config.clone());

        let ticket_json = format!(
            r#"{{"version":1,"job_uuid":"{}","document_name":"1111.txt - notes"}}"#,
            Uuid::new_v4()
        );
        let not_pdf = b"this is not a pdf\n%%EOF";
        let frame_bytes = encode_frame(&ticket_json, not_pdf, FrameFlags::empty());

        let (mut writer, reader) = tokio::io::duplex(8 * 1024);
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
            Arc::new(FrameLimits {
                max_ticket_bytes: 4 * 1024,
                max_pdf_bytes: 64 * 1024,
            }),
            Duration::from_secs(5),
        ));
        writer.write_all(&frame_bytes).await.unwrap();
        writer.shutdown().await.unwrap();
        assert!(
            outcome.await.unwrap().is_err(),
            "non-PDF capture payload must error"
        );

        assert_eq!(tokio::fs::read(&dst).await.unwrap(), good);
        assert!(db.list_jobs(None, 10).unwrap().is_empty());
        let mut entries = tokio::fs::read_dir(&capture_root).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.ends_with(".tmp"),
                "capture temp file left behind: {name}"
            );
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
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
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

    /// Frames without PrintTicket fields stay backwards compatible 鈥?    /// `metadata.json` carries no `ticket_*` keys at all (we use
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
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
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
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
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
        let frame_limits = Arc::new(FrameLimits {
            max_ticket_bytes: 4 * 1024,
            max_pdf_bytes: 64 * 1024,
        });
        let outcome = tokio::spawn(handle_connection(
            Uuid::new_v4(),
            reader,
            config.clone(),
            jobs,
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

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Real-Named-Pipe round trip: spawns the acceptor with a unique pipe
    /// name, opens the pipe as a client (matching what
    /// `printdog-filter`'s `PipeClient::connect` does), writes a wire-v1
    /// frame, and verifies a job lands in the redb database.
    ///
    /// This covers things `tokio::io::duplex` cannot:
    /// - `ServerOptions::first_pipe_instance(true)` semantics
    /// - default Windows pipe ACL letting the same user connect
    /// - `OpenOptions::open` against a real named pipe
    /// - `ERROR_PIPE_BUSY` retry path (indirectly 鈥?same user, same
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

    /// Burst regression for the daemon-side listener pool. Clients open the
    /// same Named Pipe at nearly the same time and do not retry `open`; if the
    /// daemon only has one ready instance, at least one client should fail
    /// with ERROR_PIPE_BUSY / ERROR_FILE_NOT_FOUND.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 6)]
    async fn real_named_pipe_listener_pool_accepts_burst_without_client_open_retry() {
        use crate::worker::QueueSignal;
        use std::collections::HashSet;
        use std::time::Duration;
        use tokio::time::sleep;

        let max_accepts = 4usize;
        let unique = Uuid::new_v4().simple().to_string();
        let pipe_prefix = format!(r"\\.\pipe\printdog\burst-itest\{unique}");
        let pipe_path = format!("{pipe_prefix}\\v1");

        let label = format!("burst-pipe-{unique}");
        let (root, config, jobs) =
            build_test_env_with_pipe_and_accepts(&label, Some(&pipe_prefix), Some(max_accepts))
                .await;
        let limits = LimitGuards::from_config(&config.limits);
        let queue_signal = QueueSignal::new();
        let db_for_query = Db::open(std::path::Path::new(&config.database.path)).unwrap();

        let acceptor = spawn(config.clone(), jobs, limits, queue_signal);
        sleep(Duration::from_millis(500)).await;

        let mut expected = Vec::with_capacity(max_accepts);
        let mut frames = Vec::with_capacity(max_accepts);
        for idx in 0..max_accepts {
            let job_name = format!("burst-pipe-itest-{idx}");
            let pdf = format!(
                "%PDF-1.7\nburst client {idx}\n{}\n%%EOF",
                "x".repeat(idx + 1)
            )
            .into_bytes();
            let ticket = format!(
                r#"{{"version":1,"job_uuid":"{}","job_name":"{}"}}"#,
                Uuid::new_v4(),
                job_name
            );
            expected.push((job_name, pdf.len() as i64));
            frames.push(encode_frame(&ticket, &pdf, FrameFlags::empty()));
        }

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(max_accepts));
        let mut open_tasks = Vec::with_capacity(max_accepts);
        for _ in 0..max_accepts {
            let pipe_path_for_open = pipe_path.clone();
            let barrier = barrier.clone();
            open_tasks.push(tokio::task::spawn_blocking(move || {
                use std::fs::OpenOptions;
                barrier.wait();
                OpenOptions::new()
                    .write(true)
                    .read(false)
                    .open(&pipe_path_for_open)
            }));
        }

        let mut clients = Vec::with_capacity(max_accepts);
        for task in open_tasks {
            let client = task.await.expect("burst open task panicked").expect(
                "burst client open must succeed without retry when listener pool is pre-created",
            );
            clients.push(client);
        }

        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            for (mut client, frame) in clients.into_iter().zip(frames) {
                client.write_all(&frame)?;
                client.flush()?;
            }
            Ok::<(), std::io::Error>(())
        })
        .await
        .expect("burst write task panicked")
        .expect("burst pipe writes must succeed");

        let jobs_seen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let listing = db_for_query.list_jobs(None, 50).unwrap_or_default();
                let names: HashSet<String> =
                    listing.iter().filter_map(|job| job.name.clone()).collect();
                if expected.iter().all(|(name, _)| names.contains(name)) {
                    break listing;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("burst jobs not visible within 5s");

        for (name, size_bytes) in &expected {
            let job = jobs_seen
                .iter()
                .find(|job| job.name.as_deref() == Some(name.as_str()))
                .expect("expected burst job must be present");
            assert_eq!(job.size_bytes, *size_bytes);
            assert_eq!(job.status, JobStatus::Queued);
            assert_eq!(job.printer, "default");
        }

        acceptor.abort();
        sleep(Duration::from_millis(50)).await;
        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    /// Vendor-style soak regression: 100 valid jobs arrive in ten waves with
    /// mixed payload sizes, slow chunked writes, and delayed first bytes. Each
    /// wave also includes a truncated client to prove malformed vendor traffic
    /// cannot consume listener slots or block later valid jobs.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn real_named_pipe_vendor_style_100_job_soak_keeps_listener_healthy() {
        use crate::worker::QueueSignal;
        use std::collections::HashSet;
        use tokio::time::sleep;

        const VALID_JOBS: usize = 100;
        const WAVE_SIZE: usize = 10;

        let unique = Uuid::new_v4().simple().to_string();
        let pipe_prefix = format!(r"\\.\pipe\printdog\vendor-soak-itest\{unique}");
        let pipe_path = format!("{pipe_prefix}\\v1");
        let label = format!("vendor-soak-pipe-{unique}");
        let (root, config, jobs) =
            build_test_env_with_pipe_and_accepts(&label, Some(&pipe_prefix), Some(16)).await;
        let limits = LimitGuards::from_config(&config.limits);
        let queue_signal = QueueSignal::new();
        let db_for_query = Db::open(std::path::Path::new(&config.database.path)).unwrap();
        let acceptor = spawn(config.clone(), jobs, limits, queue_signal);
        sleep(Duration::from_millis(500)).await;

        let mut expected_names = Vec::with_capacity(VALID_JOBS);
        let mut max_open_attempts = 0u32;
        for wave_start in (0..VALID_JOBS).step_by(WAVE_SIZE) {
            let mut writers = Vec::with_capacity(WAVE_SIZE + 1);
            for idx in wave_start..wave_start + WAVE_SIZE {
                let job_name = format!("vendor-soak-{idx:03}");
                let body_padding = "x".repeat(1_024 + (idx % 32) * 257);
                let pdf = format!("%PDF-1.7\nvendor job {idx}\n{body_padding}\n%%EOF").into_bytes();
                let ticket = format!(
                    r#"{{"version":1,"job_uuid":"{}","job_name":"{}"}}"#,
                    Uuid::new_v4(),
                    job_name
                );
                let frame = encode_frame(&ticket, &pdf, FrameFlags::empty());
                let pipe_path = pipe_path.clone();
                let chunk_size = match idx % 4 {
                    0 => 64,
                    1 => 1_024,
                    2 => 4_096,
                    _ => frame.len(),
                };
                let prewrite_delay = if idx % 10 == 0 {
                    Duration::from_millis(25)
                } else {
                    Duration::ZERO
                };
                writers.push(tokio::task::spawn_blocking(move || {
                    write_vendor_pipe_frame(&pipe_path, &frame, chunk_size, prewrite_delay)
                }));
                expected_names.push(job_name);
            }

            // A real vendor process can crash after opening the pipe. Feed one
            // truncated header per wave; the listener must recover immediately.
            let pipe_path_for_bad_client = pipe_path.clone();
            writers.push(tokio::task::spawn_blocking(move || {
                write_vendor_pipe_frame(
                    &pipe_path_for_bad_client,
                    b"PDOG",
                    4,
                    Duration::from_millis(5),
                )
            }));

            for writer in writers {
                let attempts = writer
                    .await
                    .expect("vendor writer task panicked")
                    .expect("vendor writer must connect and finish");
                max_open_attempts = max_open_attempts.max(attempts);
            }
        }

        let expected: HashSet<String> = expected_names.into_iter().collect();
        let jobs_seen = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let listing = db_for_query.list_jobs(None, 200).unwrap_or_default();
                let names: HashSet<String> =
                    listing.iter().filter_map(|job| job.name.clone()).collect();
                if expected.is_subset(&names) {
                    break listing;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("100 vendor-style jobs not visible within 30s");

        assert_eq!(
            jobs_seen
                .iter()
                .filter(|job| job
                    .name
                    .as_deref()
                    .is_some_and(|name| expected.contains(name)))
                .count(),
            VALID_JOBS
        );
        assert!(
            jobs_seen
                .iter()
                .filter(|job| {
                    job.name
                        .as_deref()
                        .is_some_and(|name| expected.contains(name))
                })
                .all(|job| job.status == JobStatus::Queued),
            "all valid vendor-style jobs must remain queued"
        );

        // A final canary after all 100 jobs + 10 malformed clients proves the
        // pipe listener is still alive instead of degrading over time.
        let canary_name = "vendor-soak-final-canary";
        let canary_ticket = format!(
            r#"{{"version":1,"job_uuid":"{}","job_name":"{}"}}"#,
            Uuid::new_v4(),
            canary_name
        );
        let canary = encode_frame(
            &canary_ticket,
            b"%PDF-1.7\nfinal canary\n%%EOF",
            FrameFlags::empty(),
        );
        write_vendor_pipe_frame(&pipe_path, &canary, canary.len(), Duration::ZERO)
            .expect("listener must accept final canary after soak");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if db_for_query
                    .list_jobs(None, 200)
                    .unwrap_or_default()
                    .iter()
                    .any(|job| job.name.as_deref() == Some(canary_name))
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("final canary not visible within 5s");

        eprintln!(
            "vendor soak accepted {VALID_JOBS} valid jobs plus 10 malformed clients; max open attempts={max_open_attempts}"
        );
        acceptor.abort();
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
