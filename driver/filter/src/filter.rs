//! `PrintDogFilter`: the per-job orchestrator.
//!
//! Pipeline (P2-2):
//!
//! 1. Buffer the spooler's XPS input to a `Vec<u8>`, accounting pages and
//!    RSS through `ResourceGuard`. Buffering is required because the wire
//!    frame header carries `pdf_len` upfront and named pipes cannot be
//!    seeked.
//! 2. Resolve a [`PdfWriter`] from `[PdfBackend]` (env-driven, `auto` by
//!    default). `auto` tries pdfium and falls back to the stub passthrough
//!    if `pdfium.dll` is missing; `pdfium` is strict; `stub` is the P1
//!    behavior.
//! 3. Render the PDF body to an in-memory `Vec<u8>` (writer.begin →
//!    write_page → end). Stub writes raw XPS bytes; pdfium writes a real
//!    minimal PDF (one blank A4 in P2-2; XPS-content mapping lands in P2-3).
//! 4. Write the wire frame: header(pdf_len = body.len()), ticket, body in
//!    64 KiB pipe chunks, trailer.
//!
//! The COM trampoline that bridges `IPrintPipelineFilter::StartOperation`
//! into `PrintDogFilter::run` lives in `com_filter.rs`.

use crate::core::capture;
use crate::core::error::{FilterError, FilterResult};
use crate::core::resource_guard::ResourceLimits;
use crate::ipc::FrameFlags;
use crate::ipc::pipe_client::{DEFAULT_PIPE_NAME, PipeClient};
use crate::job_context::JobContext;
use crate::pdf::{PdfBackend, PdfRenderTiming, PdfWriter, resolve_writer};
use crate::ticket::ParsedPrintTicket;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::time::{Duration, Instant};

/// Default connect timeout. If the daemon is up, the pipe should accept
/// almost immediately; 15s gives grace for daemon service recovery and
/// daemon-side acceptor permit contention during burst printing.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Match `XpsPassthroughReader::STREAM_CHUNK_BYTES` and the daemon-side
/// `PDF_COPY_CHUNK` so we move the same granularity end to end on the wire.
const PIPE_CHUNK_BYTES: usize = 64 * 1024;

pub struct PrintDogFilter {
    pub pipe_name: String,
    pub limits: ResourceLimits,
    pub connect_timeout: Duration,
    pub backend: PdfBackend,
}

impl Default for PrintDogFilter {
    fn default() -> Self {
        Self {
            pipe_name: std::env::var("PRINTDOG_PIPE_NAME")
                .unwrap_or_else(|_| DEFAULT_PIPE_NAME.to_string()),
            limits: ResourceLimits::default(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            backend: PdfBackend::from_env(),
        }
    }
}

impl PrintDogFilter {
    /// Construct a filter pinned to a specific backend (used by unit tests).
    pub fn with_backend(backend: PdfBackend) -> Self {
        Self {
            backend,
            ..Self::default()
        }
    }

    /// Run a single print job. Generic over the input reader so unit tests
    /// can drive it from `Cursor`s without a real spooler.
    ///
    /// Thin shell over [`Self::run_inner`]: it owns the [`JobContext`] (whose
    /// construction cannot fail) so that on *any* downstream error it can
    /// still write a detailed per-job exception log keyed by `job_uuid`.
    pub fn run<R: Read>(&self, input: R, ticket: ParsedPrintTicket) -> FilterResult<JobOutcome> {
        self.run_with_document_name(input, ticket, None)
    }

    pub fn run_with_document_name<R: Read>(
        &self,
        input: R,
        ticket: ParsedPrintTicket,
        document_name: Option<String>,
    ) -> FilterResult<JobOutcome> {
        let mut ctx = JobContext::new_with_document_name(ticket, self.limits, document_name);
        let mut xps_len = 0usize;
        match self.run_inner(input, &mut ctx, &mut xps_len) {
            Ok(outcome) => Ok(outcome),
            Err(e) => {
                // Exception logs are always written, regardless of retention,
                // so a failed job is never silently lost. Best-effort.
                capture::write_exception_log(&ctx.job_uuid, &e, &ctx.ticket, xps_len);
                Err(e)
            }
        }
    }

    /// The job pipeline proper. `ctx` is owned by [`Self::run`] so its
    /// `job_uuid` and enriched ticket survive into the exception-log path;
    /// `xps_len` is written back as soon as the input is buffered so a
    /// failure past that point can report the real payload size.
    fn run_inner<R: Read>(
        &self,
        input: R,
        ctx: &mut JobContext,
        xps_len: &mut usize,
    ) -> FilterResult<JobOutcome> {
        let started = Instant::now();

        // Step 1: buffer XPS, accounting pages + RSS. Buffering is required
        // because the wire frame header carries `pdf_len` upfront and named
        // pipes cannot be seeked.
        tracing::info!("[printdog_filter] reading XPS input stream");
        let xps_read_started = Instant::now();
        let xps_bytes = read_to_vec(input, &ctx.guard)?;
        let xps_read_ms = elapsed_ms(xps_read_started);
        let xps_sha256 = sha256_hex(&xps_bytes);
        *xps_len = xps_bytes.len();
        tracing::info!(
            xps_bytes = xps_bytes.len(),
            backend = ?self.backend,
            elapsed_ms = xps_read_ms,
            "[printdog_filter] XPS input buffered"
        );
        if xps_bytes.is_empty() {
            return Err(FilterError::BadInput(
                "input stream ended without document bytes".to_string(),
            ));
        }

        let ticket_started = Instant::now();
        if ctx
            .document_name
            .as_deref()
            .is_none_or(|name| name.trim().is_empty())
        {
            ctx.document_name = crate::xps::extract_document_name(&xps_bytes);
        }

        // Step 1b: enrich the ticket from the XPS PrintTicket part. The COM
        // trampoline currently passes `ParsedPrintTicket::default()`; this
        // fills in user-selected paper size / orientation / copies / color /
        // duplex without clobbering anything the caller already supplied.
        enrich_ticket_from_xps(&mut ctx.ticket, &xps_bytes);

        let ticket_json = build_ticket_json(ctx);
        let ticket_bytes = ticket_json.as_bytes();
        let ticket_ms = elapsed_ms(ticket_started);
        tracing::info!(
            ticket_bytes = ticket_bytes.len(),
            copies = ?ctx.ticket.copies,
            orientation = ?ctx.ticket.orientation,
            paper_w_mm = ?ctx.ticket.paper_width_mm,
            paper_h_mm = ?ctx.ticket.paper_height_mm,
            elapsed_ms = ticket_ms,
            "[printdog_filter] ticket prepared"
        );

        // Step 2 + 3: render PDF to Vec<u8>. When the Windows pipeline has
        // already run PDFRenderFilter.dll, our input stream is PDF and should
        // bypass all legacy XPS backends, including MuPDF.
        let render_started = Instant::now();
        let (rendered, backend_resolve_ms) =
            if let Some(rendered) = render_pdf_passthrough(&xps_bytes) {
                (rendered, 0)
            } else {
                let backend_resolve_started = Instant::now();
                let mut writer = resolve_writer(self.backend)?;
                let backend_resolve_ms = elapsed_ms(backend_resolve_started);
                let rendered = render_pdf(writer.as_mut(), &xps_bytes, &ctx.ticket)?;
                (rendered, backend_resolve_ms)
            };
        let pdf_render_ms = elapsed_ms(render_started);
        let pdf_sha256 = sha256_hex(&rendered.bytes);
        tracing::info!(
            pdf_bytes = rendered.bytes.len(),
            backend_resolve_ms,
            elapsed_ms = pdf_render_ms,
            "[printdog_filter] PDF body rendered"
        );

        // Capture diagnostics only. The daemon owns `[capture].pdf_dir` so a
        // successful print produces one flat PDF copy, with the final queued
        // bytes and the daemon's current config.
        let capture_started = std::time::Instant::now();
        let diagnostics_enabled = capture::config().retention_days > 0;
        if diagnostics_enabled {
            let metadata_json = build_diagnostics_metadata_json(
                ctx,
                &ticket_json,
                &xps_bytes,
                &xps_sha256,
                &rendered,
                &pdf_sha256,
                self,
                xps_read_ms,
                ticket_ms,
                backend_resolve_ms,
                pdf_render_ms,
            );
            capture::write_diagnostics(&ctx.job_uuid, &metadata_json, &ticket_json);
        }
        let pruned = capture::prune_log_dir();
        let capture_ms = elapsed_ms(capture_started);
        tracing::info!(
            target: "printdog::perf",
            diagnostics_enabled,
            pruned,
            capture_ms,
            "[printdog_filter] capture maintenance completed"
        );

        // Step 4: connect pipe and emit the wire frame.
        tracing::info!(
            pipe_name = %self.pipe_name,
            connect_timeout_ms = self.connect_timeout.as_millis() as u64,
            "[printdog_filter] connecting daemon pipe"
        );
        let pipe_connect_started = Instant::now();
        let mut pipe = PipeClient::connect(&self.pipe_name, self.connect_timeout)?;
        let pipe_connect_ms = elapsed_ms(pipe_connect_started);
        tracing::info!(
            elapsed_ms = pipe_connect_ms,
            "[printdog_filter] daemon pipe connected"
        );

        let pipe_write_started = Instant::now();
        pipe.write_header(
            FrameFlags::empty(),
            ticket_bytes.len() as u32,
            rendered.bytes.len() as u64,
        )?;
        pipe.write_ticket(ticket_bytes)?;
        for chunk in rendered.bytes.chunks(PIPE_CHUNK_BYTES) {
            pipe.write_pdf_chunk(chunk)?;
        }
        pipe.write_trailer()?;
        let pipe_write_ms = elapsed_ms(pipe_write_started);
        let total_ms = elapsed_ms(started);
        let pipe_bytes_written = pipe.bytes_written();
        tracing::info!(
            body_bytes = rendered.bytes.len() as u64,
            pipe_bytes_written,
            elapsed_ms = pipe_write_ms,
            "[printdog_filter] frame written"
        );
        tracing::info!(
            target: "printdog::perf",
            job_uuid = %ctx.job_uuid,
            document_name = ?ctx.document_name,
            backend = ?self.backend,
            xps_bytes = xps_bytes.len() as u64,
            ticket_bytes = ticket_bytes.len() as u64,
            pdf_bytes = rendered.bytes.len() as u64,
            pipe_bytes_written,
            xps_read_ms,
            ticket_ms,
            backend_resolve_ms,
            pdf_render_ms,
            capture_ms,
            pipe_connect_ms,
            pipe_write_ms,
            total_ms,
            "[printdog_filter] print job timing"
        );
        drop(pipe);

        let timing = FilterTimingLog {
            job_uuid: ctx.job_uuid.clone(),
            document_name: ctx.document_name.clone(),
            captured_at_local: capture::local_timestamp(),
            backend: format!("{:?}", self.backend),
            xps_bytes: xps_bytes.len() as u64,
            xps_sha256,
            page_count: rendered.page_count,
            ticket_bytes: ticket_bytes.len() as u64,
            pdf_bytes: rendered.bytes.len() as u64,
            pdf_sha256,
            pipe_bytes_written,
            xps_read_ms,
            ticket_ms,
            backend_resolve_ms,
            pdf_render_ms,
            capture_ms,
            pipe_connect_ms,
            pipe_write_ms,
            total_ms,
            backend_timing: rendered.backend_timing,
        };
        if let Err(err) = self.send_timing_log(&timing) {
            tracing::warn!(
                error = %err,
                "[printdog_filter] failed to send timing log frame"
            );
        }

        Ok(JobOutcome {
            job_uuid: ctx.job_uuid.clone(),
            body_bytes: rendered.bytes.len() as u64,
            elapsed: started.elapsed(),
        })
    }

    /// Send an ABORT frame to the daemon. Used when the spooler tells us to
    /// stop or when a `ResourceGuard` cap trips before we've started writing
    /// the body.
    pub fn abort(&self, reason: &str) -> FilterResult<()> {
        let mut pipe = PipeClient::connect(&self.pipe_name, self.connect_timeout)?;
        let ticket = format!(
            r#"{{"version":1,"job_uuid":"00000000-0000-0000-0000-000000000000","extra":{{"reason":"{}"}}}}"#,
            reason.replace('"', "'")
        );
        let bytes = ticket.as_bytes();
        pipe.write_header(FrameFlags::ABORT, bytes.len() as u32, 0)?;
        pipe.write_ticket(bytes)?;
        pipe.write_trailer()?;
        Ok(())
    }

    fn send_timing_log(&self, timing: &FilterTimingLog) -> FilterResult<()> {
        let log_json = build_timing_log_json(timing);
        let bytes = log_json.as_bytes();
        let mut pipe = PipeClient::connect(&self.pipe_name, self.connect_timeout)?;
        pipe.write_header(FrameFlags::LOG, bytes.len() as u32, 0)?;
        pipe.write_ticket(bytes)?;
        pipe.write_trailer()?;
        Ok(())
    }
}

#[derive(Debug)]
pub struct JobOutcome {
    pub job_uuid: String,
    pub body_bytes: u64,
    pub elapsed: Duration,
}

/// Render the PDF body bytes from buffered XPS input.
///
/// Page count is probed from the OPC central directory. On parse failure
/// (corrupt/non-XPS bytes, e.g. a stub-mode mock filter feeding placeholder
/// data), we fall back to 1 page so the wire frame stays valid. The writer
/// trait's `render_pages` default impl ignores `page_count` and `ticket` —
/// only pdfium uses them (page count drives the per-FixedPage emit loop;
/// ticket provides a paper-size fallback when a FixedPage has no
/// Width/Height).
struct RenderedPdf {
    bytes: Vec<u8>,
    page_count: u32,
    backend_timing: Option<PdfRenderTiming>,
}

fn render_pdf(
    writer: &mut dyn PdfWriter,
    xps_bytes: &[u8],
    ticket: &ParsedPrintTicket,
) -> FilterResult<RenderedPdf> {
    if let Some(rendered) = render_pdf_passthrough(xps_bytes) {
        return Ok(rendered);
    }

    let page_count = crate::xps::count_pages(xps_bytes).unwrap_or(1).max(1);
    tracing::info!(
        page_count,
        xps_bytes = xps_bytes.len(),
        "[printdog_filter] XPS page count"
    );
    let mut buf: Vec<u8> = Vec::new();
    writer.render_pages(&mut buf, xps_bytes, page_count, ticket)?;
    Ok(RenderedPdf {
        bytes: buf,
        page_count,
        backend_timing: writer.render_timing(),
    })
}

fn render_pdf_passthrough(pdf_bytes: &[u8]) -> Option<RenderedPdf> {
    if !pdf_bytes.starts_with(b"%PDF-") {
        return None;
    }

    let page_count = count_pdf_pages(pdf_bytes).unwrap_or(1).max(1);
    tracing::info!(
        page_count,
        pdf_bytes = pdf_bytes.len(),
        "[printdog_filter] input stream is already PDF; bypassing PDF backend"
    );
    Some(RenderedPdf {
        bytes: pdf_bytes.to_vec(),
        page_count,
        backend_timing: Some(PdfRenderTiming {
            backend_name: "pdf-passthrough".to_string(),
            pages: page_count,
            total_ms: 0,
            ..Default::default()
        }),
    })
}

fn count_pdf_pages(pdf_bytes: &[u8]) -> Option<u32> {
    if !pdf_bytes.starts_with(b"%PDF-") {
        return None;
    }

    let mut count = 0u32;
    let mut offset = 0usize;
    while let Some(pos) = find_bytes(&pdf_bytes[offset..], b"/Type") {
        let mut idx = offset + pos + b"/Type".len();
        while idx < pdf_bytes.len() && pdf_bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if !pdf_bytes[idx..].starts_with(b"/Page") {
            offset = idx.saturating_add(1);
            continue;
        }
        let after = idx + b"/Page".len();
        if after < pdf_bytes.len() && is_pdf_name_byte(pdf_bytes[after]) {
            offset = after;
            continue;
        }
        count = count.saturating_add(1);
        offset = after;
    }

    if count > 0 { Some(count) } else { None }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn is_pdf_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'!' | b'#'..=b'&' | b'*'..=b'+' | b'-'..=b'.')
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug)]
struct FilterTimingLog {
    job_uuid: String,
    document_name: Option<String>,
    captured_at_local: String,
    backend: String,
    xps_bytes: u64,
    xps_sha256: String,
    page_count: u32,
    ticket_bytes: u64,
    pdf_bytes: u64,
    pdf_sha256: String,
    pipe_bytes_written: u64,
    xps_read_ms: u64,
    ticket_ms: u64,
    backend_resolve_ms: u64,
    pdf_render_ms: u64,
    capture_ms: u64,
    pipe_connect_ms: u64,
    pipe_write_ms: u64,
    total_ms: u64,
    backend_timing: Option<PdfRenderTiming>,
}

fn build_timing_log_json(timing: &FilterTimingLog) -> String {
    let mut fields = json!({
        "job_uuid": &timing.job_uuid,
        "document_name": &timing.document_name,
        "captured_at_local": &timing.captured_at_local,
        "backend": &timing.backend,
        "xps_bytes": timing.xps_bytes,
        "xps_sha256": &timing.xps_sha256,
        "page_count": timing.page_count,
        "ticket_bytes": timing.ticket_bytes,
        "pdf_bytes": timing.pdf_bytes,
        "pdf_sha256": &timing.pdf_sha256,
        "pipe_bytes_written": timing.pipe_bytes_written,
        "xps_read_ms": timing.xps_read_ms,
        "ticket_ms": timing.ticket_ms,
        "backend_resolve_ms": timing.backend_resolve_ms,
        "pdf_render_ms": timing.pdf_render_ms,
        "capture_ms": timing.capture_ms,
        "pipe_connect_ms": timing.pipe_connect_ms,
        "pipe_write_ms": timing.pipe_write_ms,
        "total_ms": timing.total_ms
    });
    if let (Some(object), Some(backend)) = (fields.as_object_mut(), timing.backend_timing.as_ref())
    {
        object.insert(
            "pdf_backend".to_string(),
            json!({
                "backend_name": &backend.backend_name,
                "external_tool": &backend.external_tool,
                "external_exit_code": backend.external_exit_code,
                "external_stdout_bytes": backend.external_stdout_bytes,
                "external_stderr_bytes": backend.external_stderr_bytes,
                "external_input_write_ms": backend.external_input_write_ms,
                "external_process_ms": backend.external_process_ms,
                "external_output_read_ms": backend.external_output_read_ms,
                "external_cleanup_ms": backend.external_cleanup_ms,
                "xps_normalized": backend.xps_normalized,
                "xps_openxps_compat": backend.xps_openxps_compat,
                "xps_clip_removed": backend.xps_clip_removed,
                "xps_page_scaled": backend.xps_page_scaled,
                "xps_normalize_ms": backend.xps_normalize_ms,
                "xps_normalized_bytes": backend.xps_normalized_bytes,
                "content_check_source_cjk": backend.content_check_source_cjk,
                "content_check_pdf_cjk": backend.content_check_pdf_cjk,
                "pages": backend.pages,
                "fonts_loaded": backend.fonts_loaded,
                "parse_ms": backend.parse_ms,
                "pdfium_acquire_ms": backend.pdfium_acquire_ms,
                "document_ms": backend.document_ms,
                "font_ms": backend.font_ms,
                "page_create_ms": backend.page_create_ms,
                "content_ms": backend.content_ms,
                "glyph_ms": backend.glyph_ms,
                "image_ms": backend.image_ms,
                "stroke_ms": backend.stroke_ms,
                "glyph_runs": backend.glyph_runs,
                "merged_glyph_runs": backend.merged_glyph_runs,
                "text_objects": backend.text_objects,
                "image_refs": backend.image_refs,
                "stroke_paths": backend.stroke_paths,
                "stroke_groups": backend.stroke_groups,
                "save_ms": backend.save_ms,
                "sink_ms": backend.sink_ms,
                "total_ms": backend.total_ms
            }),
        );
    }
    json!({
        "version": 1,
        "level": "INFO",
        "message": "filter print job timing",
        "fields": fields,
        "text": format!(
            "filter print job timing job_uuid={} document_name={} captured_at_local={} backend={} xps_bytes={} xps_sha256={} page_count={} ticket_bytes={} pdf_bytes={} pdf_sha256={} pipe_bytes_written={} xps_read_ms={} ticket_ms={} backend_resolve_ms={} pdf_render_ms={} capture_ms={} pipe_connect_ms={} pipe_write_ms={} total_ms={}",
            timing.job_uuid,
            timing.document_name.as_deref().unwrap_or("-"),
            timing.captured_at_local,
            timing.backend,
            timing.xps_bytes,
            timing.xps_sha256,
            timing.page_count,
            timing.ticket_bytes,
            timing.pdf_bytes,
            timing.pdf_sha256,
            timing.pipe_bytes_written,
            timing.xps_read_ms,
            timing.ticket_ms,
            timing.backend_resolve_ms,
            timing.pdf_render_ms,
            timing.capture_ms,
            timing.pipe_connect_ms,
            timing.pipe_write_ms,
            timing.total_ms
        )
    })
    .to_string()
}

fn build_diagnostics_metadata_json(
    ctx: &JobContext,
    ticket_json: &str,
    input_bytes: &[u8],
    input_sha256: &str,
    rendered: &RenderedPdf,
    pdf_sha256: &str,
    filter: &PrintDogFilter,
    xps_read_ms: u64,
    ticket_ms: u64,
    backend_resolve_ms: u64,
    pdf_render_ms: u64,
) -> String {
    json!({
        "version": 1,
        "job_uuid": &ctx.job_uuid,
        "document_name": &ctx.document_name,
        "captured_at_local": capture::local_timestamp(),
        "source_app": "printdog_filter",
        "diagnostics": {
            "input_persisted": false,
            "content_files": [],
            "metadata_only": true
        },
        "input": {
            "format": input_document_format(input_bytes),
            "bytes": input_bytes.len() as u64,
            "sha256": input_sha256
        },
        "ticket": {
            "bytes": ticket_json.len() as u64,
            "copies": ctx.ticket.copies,
            "orientation": &ctx.ticket.orientation,
            "color_mode": &ctx.ticket.color_mode,
            "duplex": &ctx.ticket.duplex,
            "paper_width_mm": ctx.ticket.paper_width_mm,
            "paper_height_mm": ctx.ticket.paper_height_mm
        },
        "rendered_pdf": {
            "bytes": rendered.bytes.len() as u64,
            "sha256": pdf_sha256,
            "page_count": rendered.page_count,
            "persisted_in_diagnostics": false
        },
        "backend": format!("{:?}", filter.backend),
        "pipe": {
            "name": &filter.pipe_name,
            "connect_timeout_ms": filter.connect_timeout.as_millis() as u64
        },
        "timing_ms": {
            "xps_read": xps_read_ms,
            "ticket": ticket_ms,
            "backend_resolve": backend_resolve_ms,
            "pdf_render": pdf_render_ms
        }
    })
    .to_string()
}

fn input_document_format(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"%PDF-") {
        "pdf"
    } else {
        "xps"
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Pull the job-level PrintTicket out of the buffered XPS package and
/// fold any fields the caller-supplied ticket left as `None`. Caller
/// fields always win — if the COM trampoline ever starts handing us a
/// ticket from `IPrintPipelinePropertyBag`, we don't blow it away.
///
/// Failures (no rels chain, no PrintTicket part, malformed XML) are
/// logged at info and otherwise silent: the default ticket is a valid
/// fallback that just doesn't carry user selections.
fn enrich_ticket_from_xps(ticket: &mut ParsedPrintTicket, xps_bytes: &[u8]) {
    let xml = match crate::xps::extract_print_ticket_xml(xps_bytes) {
        Some(s) => s,
        None => {
            tracing::info!(
                "[printdog_filter] no PrintTicket part found in XPS package; ticket stays default"
            );
            return;
        }
    };
    let parsed = match crate::ticket::parse_minimal(&xml) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "[printdog_filter] PrintTicket XML parse failed; ticket stays default"
            );
            return;
        }
    };
    if ticket.paper_width_mm.is_none() {
        ticket.paper_width_mm = parsed.paper_width_mm;
    }
    if ticket.paper_height_mm.is_none() {
        ticket.paper_height_mm = parsed.paper_height_mm;
    }
    if ticket.orientation.is_none() {
        ticket.orientation = parsed.orientation;
    }
    if ticket.copies.is_none() {
        ticket.copies = parsed.copies;
    }
    if ticket.color_mode.is_none() {
        ticket.color_mode = parsed.color_mode;
    }
    if ticket.duplex.is_none() {
        ticket.duplex = parsed.duplex;
    }
}

/// Build the daemon-side `ticket_json` from the spooler's parsed
/// PrintTicket + this job's correlation UUID.
fn build_ticket_json(ctx: &JobContext) -> String {
    let mut s = String::with_capacity(256);
    s.push('{');
    s.push_str(r#""version":1,"#);
    s.push_str(&format!(r#""job_uuid":"{}","#, ctx.job_uuid));
    s.push_str(r#""source_app":"printdog_filter","#);
    if let Some(name) = ctx.document_name.as_deref() {
        s.push_str(r#""document_name":""#);
        push_json_string_body(&mut s, name);
        s.push_str("\",");
    }
    if let Some(c) = ctx.ticket.copies {
        s.push_str(&format!(r#""copies":{c},"#));
    }
    if let Some(o) = ctx.ticket.orientation.as_deref() {
        s.push_str(&format!(r#""orientation":"{o}","#));
    }
    if let Some(c) = ctx.ticket.color_mode.as_deref() {
        s.push_str(&format!(r#""color_mode":"{c}","#));
    }
    if let Some(d) = ctx.ticket.duplex.as_deref() {
        s.push_str(&format!(r#""duplex":"{d}","#));
    }
    if let (Some(w), Some(h)) = (ctx.ticket.paper_width_mm, ctx.ticket.paper_height_mm) {
        // Use Debug formatting so 210.0 stays "210.0" instead of "210" — the
        // daemon's serde_json otherwise parses it as integer, breaking
        // round-trip equality with [210.0, 297.0].
        s.push_str(&format!(r#""paper_size_mm":[{w:?},{h:?}],"#));
    }
    // Strip trailing comma if present.
    if s.ends_with(',') {
        s.pop();
    }
    s.push('}');
    s
}

fn push_json_string_body(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
}

fn read_to_vec<R: Read>(
    mut input: R,
    guard: &crate::core::resource_guard::ResourceGuard,
) -> FilterResult<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; crate::xps::reader::STREAM_CHUNK_BYTES];
    loop {
        let n = input.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        guard.account_page()?;
        guard.check_rss_periodic()?;
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::stub::PassthroughXpsWriter;

    #[test]
    fn ticket_json_includes_only_present_fields() {
        let ctx = JobContext::new(
            ParsedPrintTicket {
                copies: Some(2),
                orientation: Some("landscape".into()),
                color_mode: None,
                duplex: None,
                paper_width_mm: Some(210.0),
                paper_height_mm: Some(297.0),
            },
            ResourceLimits::default(),
        );
        let json: serde_json::Value = serde_json::from_str(&build_ticket_json(&ctx)).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["copies"], 2);
        assert_eq!(json["orientation"], "landscape");
        assert!(json.get("color_mode").is_none());
        assert!(json.get("duplex").is_none());
        assert_eq!(json["paper_size_mm"], serde_json::json!([210.0, 297.0]));
    }

    #[test]
    fn ticket_json_minimum_fields_only() {
        let ctx = JobContext::new(ParsedPrintTicket::default(), ResourceLimits::default());
        let json: serde_json::Value = serde_json::from_str(&build_ticket_json(&ctx)).unwrap();
        assert_eq!(json["version"], 1);
        assert!(json["job_uuid"].is_string());
        assert!(json.get("copies").is_none());
    }

    #[test]
    fn ticket_json_includes_document_name() {
        let ctx = JobContext::new_with_document_name(
            ParsedPrintTicket::default(),
            ResourceLimits::default(),
            Some("EMR-患者签名-cc6c95c9-d5a1-4cae-be0d-a9e05f79a9d9".into()),
        );
        let json: serde_json::Value = serde_json::from_str(&build_ticket_json(&ctx)).unwrap();
        assert_eq!(
            json["document_name"],
            "EMR-患者签名-cc6c95c9-d5a1-4cae-be0d-a9e05f79a9d9"
        );
    }

    #[test]
    fn diagnostics_metadata_records_searchable_attributes_without_content_files() {
        let ctx = JobContext::new_with_document_name(
            ParsedPrintTicket {
                copies: Some(2),
                orientation: Some("portrait".into()),
                color_mode: Some("color".into()),
                duplex: Some("none".into()),
                paper_width_mm: Some(210.0),
                paper_height_mm: Some(297.0),
            },
            ResourceLimits::default(),
            Some("PdfPrint_EMR-test".into()),
        );
        let input = b"%PDF-1.7\ninput\n%%EOF";
        let rendered = RenderedPdf {
            bytes: b"%PDF-1.7\noutput\n%%EOF".to_vec(),
            page_count: 3,
            backend_timing: None,
        };
        let filter = PrintDogFilter {
            pipe_name: r"\\.\pipe\printdog\spool\v1".to_string(),
            limits: ResourceLimits::default(),
            connect_timeout: Duration::from_secs(5),
            backend: PdfBackend::Stub,
        };

        let metadata: serde_json::Value = serde_json::from_str(&build_diagnostics_metadata_json(
            &ctx,
            r#"{"version":1}"#,
            input,
            "input-sha",
            &rendered,
            "pdf-sha",
            &filter,
            1,
            2,
            3,
            4,
        ))
        .unwrap();

        assert_eq!(metadata["job_uuid"], ctx.job_uuid);
        assert_eq!(metadata["document_name"], "PdfPrint_EMR-test");
        assert_eq!(metadata["diagnostics"]["metadata_only"], true);
        assert_eq!(metadata["diagnostics"]["input_persisted"], false);
        assert!(
            metadata["diagnostics"]["content_files"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(metadata["input"]["format"], "pdf");
        assert_eq!(metadata["input"]["bytes"], input.len() as u64);
        assert_eq!(metadata["rendered_pdf"]["page_count"], 3);
        assert_eq!(metadata["rendered_pdf"]["persisted_in_diagnostics"], false);
        assert_eq!(metadata["ticket"]["copies"], 2);
        assert_eq!(metadata["timing_ms"]["pdf_render"], 4);
    }

    #[test]
    fn render_pdf_with_stub_writes_xps_payload_unchanged() {
        let mut writer = PassthroughXpsWriter::new();
        let xps = b"<stub xps payload bytes>";
        let ticket = ParsedPrintTicket::default();
        let out = render_pdf(&mut writer, xps, &ticket).unwrap();
        // Stub passthrough emits the exact XPS bytes — wire body equals input.
        assert_eq!(out.bytes.as_slice(), xps);
    }

    #[test]
    fn empty_input_is_rejected_before_render_or_pipe_connect() {
        let filter = PrintDogFilter::with_backend(PdfBackend::Stub);
        let err = filter
            .run(
                std::io::Cursor::new(Vec::<u8>::new()),
                ParsedPrintTicket::default(),
            )
            .unwrap_err();

        assert!(matches!(err, FilterError::BadInput(_)));
        assert!(err.to_string().contains("without document bytes"));
    }

    #[test]
    fn render_pdf_passthrough_skips_backend_when_input_is_already_pdf() {
        struct FailingWriter;
        impl PdfWriter for FailingWriter {
            fn begin(&mut self, _sink: &mut dyn std::io::Write) -> FilterResult<()> {
                panic!("PDF passthrough should not call backend begin");
            }

            fn write_page(
                &mut self,
                _sink: &mut dyn std::io::Write,
                _xps_page_bytes: &[u8],
            ) -> FilterResult<()> {
                panic!("PDF passthrough should not call backend write_page");
            }

            fn end(&mut self, _sink: &mut dyn std::io::Write) -> FilterResult<()> {
                panic!("PDF passthrough should not call backend end");
            }

            fn bytes_written(&self) -> u64 {
                0
            }
        }

        let pdf = br#"%PDF-1.7
1 0 obj
<< /Type /Pages /Kids [2 0 R] /Count 1 >>
endobj
2 0 obj
<< /Type /Page /Parent 1 0 R >>
endobj
"#;
        let mut writer = FailingWriter;
        let out = render_pdf(&mut writer, pdf, &ParsedPrintTicket::default()).unwrap();

        assert_eq!(out.bytes.as_slice(), pdf);
        assert_eq!(out.page_count, 1);
        assert_eq!(out.backend_timing.unwrap().backend_name, "pdf-passthrough");
    }

    /// XPS that carries a job-level PrintTicket fills in fields the input
    /// ticket left as `None`.
    #[test]
    fn enrich_ticket_from_xps_fills_blanks() {
        let xps = synth_xps_with_print_ticket(
            r#"<psf:PrintTicket xmlns:psf="x" xmlns:psk="y">
  <psf:Feature name="psk:PageOrientation"><psf:Option name="psk:Landscape"/></psf:Feature>
  <psf:ParameterInit name="psk:JobCopiesAllDocuments"><psf:Value>5</psf:Value></psf:ParameterInit>
  <psf:ParameterInit name="psk:PageMediaSizeMediaSizeWidth"><psf:Value>215900</psf:Value></psf:ParameterInit>
  <psf:ParameterInit name="psk:PageMediaSizeMediaSizeHeight"><psf:Value>279400</psf:Value></psf:ParameterInit>
</psf:PrintTicket>"#,
        );
        let mut t = ParsedPrintTicket::default();
        enrich_ticket_from_xps(&mut t, &xps);
        assert_eq!(t.orientation.as_deref(), Some("landscape"));
        assert_eq!(t.copies, Some(5));
        assert_eq!(t.paper_width_mm, Some(215.9));
        assert_eq!(t.paper_height_mm, Some(279.4));
    }

    /// Caller-supplied ticket fields are preserved when the XPS PrintTicket
    /// disagrees — guard against a future COM-side ticket source clobbering
    /// itself.
    #[test]
    fn enrich_ticket_from_xps_does_not_overwrite_existing_fields() {
        let xps = synth_xps_with_print_ticket(
            r#"<psf:PrintTicket xmlns:psf="x" xmlns:psk="y">
  <psf:Feature name="psk:PageOrientation"><psf:Option name="psk:Landscape"/></psf:Feature>
</psf:PrintTicket>"#,
        );
        let mut t = ParsedPrintTicket {
            orientation: Some("portrait".into()),
            ..Default::default()
        };
        enrich_ticket_from_xps(&mut t, &xps);
        assert_eq!(t.orientation.as_deref(), Some("portrait"));
    }

    /// XPS without a PrintTicket part leaves the ticket untouched.
    #[test]
    fn enrich_ticket_from_xps_no_print_ticket_is_noop() {
        // Just an empty ZIP — no _rels, no PT — extract returns None.
        use std::io::Cursor;
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.finish().unwrap();
        }
        let mut t = ParsedPrintTicket::default();
        enrich_ticket_from_xps(&mut t, &buf);
        assert!(t.orientation.is_none());
        assert!(t.paper_width_mm.is_none());
    }

    fn synth_xps_with_print_ticket(pt_xml: &str) -> Vec<u8> {
        use std::io::{Cursor, Write};
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;
        const PKG_RELS: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation"
    Target="/FixedDocumentSequence.fdseq" Id="r1"/>
</Relationships>"#;
        const FDS_RELS: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Type="http://schemas.microsoft.com/xps/2005/06/printticket"
    Target="/MetaData/Job_PT.xml" Id="r2"/>
</Relationships>"#;
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(PKG_RELS.as_bytes()).unwrap();
            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.start_file("_rels/FixedDocumentSequence.fdseq.rels", opts)
                .unwrap();
            zip.write_all(FDS_RELS.as_bytes()).unwrap();
            zip.start_file("MetaData/Job_PT.xml", opts).unwrap();
            zip.write_all(pt_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf
    }
}
