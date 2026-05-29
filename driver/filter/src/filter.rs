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
use crate::core::error::FilterResult;
use crate::core::resource_guard::ResourceLimits;
use crate::ipc::FrameFlags;
use crate::ipc::pipe_client::{DEFAULT_PIPE_NAME, PipeClient};
use crate::job_context::JobContext;
use crate::pdf::{PdfBackend, PdfWriter, resolve_writer};
use crate::ticket::ParsedPrintTicket;
use std::io::Read;
use std::time::Duration;

/// Default connect timeout. If the daemon is up, the pipe should accept
/// almost immediately; 5s gives a small grace for daemon-side acceptor
/// permit contention.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
        let started = std::time::Instant::now();

        // Step 1: buffer XPS, accounting pages + RSS. Buffering is required
        // because the wire frame header carries `pdf_len` upfront and named
        // pipes cannot be seeked.
        tracing::info!("[printdog_filter] reading XPS input stream");
        let xps_bytes = read_to_vec(input, &ctx.guard)?;
        *xps_len = xps_bytes.len();
        tracing::info!(
            xps_bytes = xps_bytes.len(),
            backend = ?self.backend,
            "[printdog_filter] XPS input buffered"
        );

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
        tracing::info!(
            ticket_bytes = ticket_bytes.len(),
            copies = ?ctx.ticket.copies,
            orientation = ?ctx.ticket.orientation,
            paper_w_mm = ?ctx.ticket.paper_width_mm,
            paper_h_mm = ?ctx.ticket.paper_height_mm,
            "[printdog_filter] ticket prepared"
        );

        // Step 2 + 3: resolve backend, render PDF to Vec<u8>.
        let mut writer = resolve_writer(self.backend)?;
        let pdf_bytes = render_pdf(writer.as_mut(), &xps_bytes, &ctx.ticket)?;
        tracing::info!(
            pdf_bytes = pdf_bytes.len(),
            "[printdog_filter] PDF body rendered"
        );

        // Capture diagnostics only. The daemon owns `[capture].pdf_dir` so a
        // successful print produces one flat PDF copy, with the final queued
        // bytes and the daemon's current config.
        let capture_started = std::time::Instant::now();
        let diagnostics_enabled = capture::config().retention_days > 0;
        if diagnostics_enabled {
            capture::write_diagnostics(&ctx.job_uuid, &xps_bytes, &ticket_json);
        }
        let pruned = capture::prune_log_dir();
        tracing::info!(
            target: "printdog::perf",
            diagnostics_enabled,
            pruned,
            capture_ms = capture_started.elapsed().as_millis() as u64,
            "[printdog_filter] capture maintenance completed"
        );

        // Step 4: connect pipe and emit the wire frame.
        tracing::info!(
            pipe_name = %self.pipe_name,
            connect_timeout_ms = self.connect_timeout.as_millis() as u64,
            "[printdog_filter] connecting daemon pipe"
        );
        let mut pipe = PipeClient::connect(&self.pipe_name, self.connect_timeout)?;
        tracing::info!("[printdog_filter] daemon pipe connected");

        pipe.write_header(
            FrameFlags::empty(),
            ticket_bytes.len() as u32,
            pdf_bytes.len() as u64,
        )?;
        pipe.write_ticket(ticket_bytes)?;
        for chunk in pdf_bytes.chunks(PIPE_CHUNK_BYTES) {
            pipe.write_pdf_chunk(chunk)?;
        }
        pipe.write_trailer()?;
        tracing::info!(
            body_bytes = pdf_bytes.len() as u64,
            pipe_bytes_written = pipe.bytes_written(),
            "[printdog_filter] frame written"
        );

        Ok(JobOutcome {
            job_uuid: ctx.job_uuid.clone(),
            body_bytes: pdf_bytes.len() as u64,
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
fn render_pdf(
    writer: &mut dyn PdfWriter,
    xps_bytes: &[u8],
    ticket: &ParsedPrintTicket,
) -> FilterResult<Vec<u8>> {
    let page_count = crate::xps::count_pages(xps_bytes).unwrap_or(1).max(1);
    tracing::info!(
        page_count,
        xps_bytes = xps_bytes.len(),
        "[printdog_filter] XPS page count"
    );
    let mut buf: Vec<u8> = Vec::new();
    writer.render_pages(&mut buf, xps_bytes, page_count, ticket)?;
    Ok(buf)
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
    fn render_pdf_with_stub_writes_xps_payload_unchanged() {
        let mut writer = PassthroughXpsWriter::new();
        let xps = b"<stub xps payload bytes>";
        let ticket = ParsedPrintTicket::default();
        let out = render_pdf(&mut writer, xps, &ticket).unwrap();
        // Stub passthrough emits the exact XPS bytes — wire body equals input.
        assert_eq!(out.as_slice(), xps);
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
