//! PDF generation strategy.
//!
//! Two implementations coexist:
//!
//! * `stub::PassthroughXpsWriter` (P1) — writes the raw XPS bytes as the
//!   "PDF" payload. Lets us verify the install → spool → filter → pipe →
//!   daemon path without depending on a real PDF backend. Output is **not**
//!   a valid PDF; opening it in a viewer fails (by design for P1).
//! * `pdfium::PdfiumWriter` (P2) — uses `pdfium-render` to produce a valid
//!   minimal PDF (one blank A4 page per `write_page` call). XPS-content
//!   mapping is deferred to P2-3; this is the parallel skeleton P2-1 ships.
//!
//! Both flow bytes through a `&mut dyn std::io::Write` sink the caller
//! supplies. The orchestrator in `filter.rs` wraps `PipeClient` as that
//! sink (PipeClient implements `Write`); unit tests pass `Vec<u8>`.
//!
//! P2-2 picks at runtime which writer to use via [`PdfBackend`], driven by
//! the `PRINTDOG_FILTER_PDF_BACKEND` env var. The selection lives outside
//! `PrintDogFilter::run` so unit tests can pin a backend without env state.

pub mod stub;

#[cfg(windows)]
mod mupdf;

#[cfg(windows)]
pub mod pdfium;

use crate::core::error::FilterError;
use crate::core::error::FilterResult;
use crate::ticket::ParsedPrintTicket;
use std::io::Write;
use std::time::Instant;

/// Runtime PDF backend selection.
///
/// Read from `PRINTDOG_FILTER_PDF_BACKEND`:
/// * `auto` (default) — try [`pdfium::PdfiumWriter`]; fall back to
///   [`stub::PassthroughXpsWriter`] with a warning if `pdfium.dll` is not
///   loadable. This is the production default: a missing pdfium dependency
///   degrades to "P1 behavior" instead of failing the whole job.
/// * `pdfium` — require pdfium; fail the job if `pdfium.dll` is missing.
///   For CI / dist test runs that want to assert pdfium is wired in.
/// * `stub` — never load pdfium (P1 raw-XPS-as-PDF passthrough). Useful
///   when the daemon side is being exercised and the bytes are inspected
///   as XPS.
///
/// Unknown values fall back to `Auto` and log a warning at first use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfBackend {
    Auto,
    Mupdf,
    Pdfium,
    Stub,
}

impl Default for PdfBackend {
    fn default() -> Self {
        Self::Auto
    }
}

impl PdfBackend {
    /// `PRINTDOG_FILTER_PDF_BACKEND` env var name.
    pub const ENV_VAR: &'static str = "PRINTDOG_FILTER_PDF_BACKEND";

    /// Parse a backend name; case-insensitive. Unknown → `Auto`.
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Self::Auto,
            "mupdf" | "mutool" => Self::Mupdf,
            "pdfium" => Self::Pdfium,
            "stub" | "passthrough" => Self::Stub,
            other => {
                tracing::warn!(
                    requested = other,
                    "[printdog_filter] unknown PRINTDOG_FILTER_PDF_BACKEND, defaulting to auto"
                );
                Self::Auto
            }
        }
    }

    /// Resolve from process env. Absent → `Auto`.
    pub fn from_env() -> Self {
        match std::env::var(Self::ENV_VAR) {
            Ok(v) => Self::parse(&v),
            Err(_) => Self::Auto,
        }
    }
}

/// Resolve the configured backend into a concrete writer.
///
/// * `Auto` — tries pdfium; on load failure logs a warning and returns the
///   stub writer (so a missing `pdfium.dll` degrades gracefully to P1
///   passthrough behavior, never blocks a print job).
/// * `Pdfium` — fails the job if pdfium is not loadable.
/// * `Stub` — never touches pdfium.
///
/// Non-Windows builds can only return the stub writer.
#[cfg(windows)]
pub fn resolve_writer(backend: PdfBackend) -> FilterResult<Box<dyn PdfWriter>> {
    match backend {
        PdfBackend::Stub => Ok(Box::new(stub::PassthroughXpsWriter::new())),
        PdfBackend::Mupdf => Ok(Box::new(mupdf::MupdfWriter::try_new()?)),
        PdfBackend::Pdfium => Ok(Box::new(pdfium::PdfiumWriter::try_new()?)),
        PdfBackend::Auto => {
            let mupdf = mupdf::MupdfWriter::try_new();
            let pdfium = pdfium::PdfiumWriter::try_new();
            match (mupdf, pdfium) {
                (Ok(mupdf), Ok(pdfium)) => {
                    tracing::info!("[printdog_filter] PDF backend = mupdf (auto, pdfium fallback)");
                    Ok(Box::new(FallbackPdfWriter::new(
                        "mupdf",
                        Box::new(mupdf),
                        "pdfium",
                        Box::new(pdfium),
                    )))
                }
                (Ok(mupdf), Err(pdfium_err)) => {
                    tracing::warn!(
                        error = %pdfium_err,
                        "[printdog_filter] pdfium unavailable; PDF backend = mupdf (auto)"
                    );
                    Ok(Box::new(mupdf))
                }
                (Err(mupdf_err), Ok(pdfium)) => {
                    tracing::info!(
                        error = %mupdf_err,
                        "[printdog_filter] mupdf unavailable; PDF backend = pdfium (auto)"
                    );
                    Ok(Box::new(pdfium))
                }
                (Err(mupdf_err), Err(pdfium_err)) => {
                    tracing::warn!(
                        mupdf_error = %mupdf_err,
                        pdfium_error = %pdfium_err,
                        "[printdog_filter] no real PDF backend available, falling back to stub passthrough"
                    );
                    Ok(Box::new(stub::PassthroughXpsWriter::new()))
                }
            }
        }
    }
}

#[cfg(not(windows))]
pub fn resolve_writer(_backend: PdfBackend) -> FilterResult<Box<dyn PdfWriter>> {
    Ok(Box::new(stub::PassthroughXpsWriter::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recording mock that captures (begin/write_page/end) call sites so we
    /// can assert the trait default `render_pages` does NOT iterate by page
    /// count (preserving stub semantics: one call with all bytes).
    #[derive(Default)]
    struct RecordingWriter {
        calls: Vec<&'static str>,
        bytes_written: u64,
    }

    impl PdfWriter for RecordingWriter {
        fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
            self.calls.push("begin");
            Ok(())
        }
        fn write_page(&mut self, _sink: &mut dyn Write, b: &[u8]) -> FilterResult<()> {
            self.calls.push("write_page");
            self.bytes_written += b.len() as u64;
            Ok(())
        }
        fn end(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
            self.calls.push("end");
            Ok(())
        }
        fn bytes_written(&self) -> u64 {
            self.bytes_written
        }
    }

    #[test]
    fn default_render_pages_calls_write_page_once_regardless_of_page_count() {
        let mut w = RecordingWriter::default();
        let mut sink: Vec<u8> = Vec::new();
        let ticket = ParsedPrintTicket::default();
        w.render_pages(&mut sink, b"some xps bytes", 7, &ticket)
            .unwrap();
        assert_eq!(w.calls, vec!["begin", "write_page", "end"]);
        assert_eq!(w.bytes_written(), b"some xps bytes".len() as u64);
    }

    #[test]
    fn parse_known_values() {
        assert_eq!(PdfBackend::parse("auto"), PdfBackend::Auto);
        assert_eq!(PdfBackend::parse("AUTO"), PdfBackend::Auto);
        assert_eq!(PdfBackend::parse(""), PdfBackend::Auto);
        assert_eq!(PdfBackend::parse("mupdf"), PdfBackend::Mupdf);
        assert_eq!(PdfBackend::parse("mutool"), PdfBackend::Mupdf);
        assert_eq!(PdfBackend::parse("pdfium"), PdfBackend::Pdfium);
        assert_eq!(PdfBackend::parse(" Pdfium "), PdfBackend::Pdfium);
        assert_eq!(PdfBackend::parse("stub"), PdfBackend::Stub);
        assert_eq!(PdfBackend::parse("passthrough"), PdfBackend::Stub);
    }

    #[test]
    fn parse_unknown_falls_back_to_auto() {
        assert_eq!(PdfBackend::parse("garbage"), PdfBackend::Auto);
    }

    #[test]
    fn default_is_auto() {
        assert_eq!(PdfBackend::default(), PdfBackend::Auto);
    }
}

struct FallbackPdfWriter {
    primary_name: &'static str,
    primary: Box<dyn PdfWriter>,
    fallback_name: &'static str,
    fallback: Box<dyn PdfWriter>,
    bytes_written: u64,
    last_timing: Option<PdfRenderTiming>,
}

impl FallbackPdfWriter {
    fn new(
        primary_name: &'static str,
        primary: Box<dyn PdfWriter>,
        fallback_name: &'static str,
        fallback: Box<dyn PdfWriter>,
    ) -> Self {
        Self {
            primary_name,
            primary,
            fallback_name,
            fallback,
            bytes_written: 0,
            last_timing: None,
        }
    }

    fn write_buffered_result(
        &mut self,
        sink: &mut dyn Write,
        bytes: &[u8],
        timing: Option<PdfRenderTiming>,
    ) -> FilterResult<()> {
        let sink_started = Instant::now();
        sink.write_all(bytes)
            .map_err(|e| FilterError::PipeUnavailable(format!("pdf sink write: {e}")))?;
        let sink_ms = elapsed_ms(sink_started);
        self.bytes_written = bytes.len() as u64;
        self.last_timing = timing.map(|mut timing| {
            timing.sink_ms = timing.sink_ms.saturating_add(sink_ms);
            timing.total_ms = timing.total_ms.saturating_add(sink_ms);
            timing
        });
        Ok(())
    }
}

impl PdfWriter for FallbackPdfWriter {
    fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn write_page(&mut self, _sink: &mut dyn Write, _xps_page_bytes: &[u8]) -> FilterResult<()> {
        Ok(())
    }

    fn end(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    fn render_timing(&self) -> Option<PdfRenderTiming> {
        self.last_timing.clone()
    }

    fn render_pages(
        &mut self,
        sink: &mut dyn Write,
        xps_bytes: &[u8],
        page_count: u32,
        ticket: &ParsedPrintTicket,
    ) -> FilterResult<()> {
        self.bytes_written = 0;
        self.last_timing = None;

        let mut primary_buf = Vec::new();
        match self
            .primary
            .render_pages(&mut primary_buf, xps_bytes, page_count, ticket)
        {
            Ok(()) => {
                let timing = self.primary.render_timing();
                self.write_buffered_result(sink, &primary_buf, timing)
            }
            Err(primary_err) => {
                tracing::warn!(
                    primary = self.primary_name,
                    fallback = self.fallback_name,
                    error = %primary_err,
                    "[printdog_filter] primary PDF backend failed; trying fallback"
                );
                let mut fallback_buf = Vec::new();
                self.fallback
                    .render_pages(&mut fallback_buf, xps_bytes, page_count, ticket)?;
                let timing = self.fallback.render_timing();
                self.write_buffered_result(sink, &fallback_buf, timing)
            }
        }
    }
}

/// Streaming PDF writer. Implementations MUST avoid buffering the full PDF
/// in memory wherever possible (architecture invariant 1). The stub never
/// buffers; pdfium-render exposes byte access only via a writer-sink, so
/// the pdfium implementation streams via a callback (no full-doc Vec).
pub trait PdfWriter {
    /// Called once before any pages. May emit a PDF header into `sink`.
    fn begin(&mut self, sink: &mut dyn Write) -> FilterResult<()>;

    /// Called once per logical page from the XPS reader.
    /// `xps_page_bytes` is the raw FixedPage XML + referenced parts
    /// (XPS-as-OPC). Stub passes through verbatim; pdfium ignores content
    /// and appends a blank A4 page (P2-3 will map content).
    fn write_page(&mut self, sink: &mut dyn Write, xps_page_bytes: &[u8]) -> FilterResult<()>;

    /// Called once after all pages. May emit xref/trailer/serialize the doc.
    fn end(&mut self, sink: &mut dyn Write) -> FilterResult<()>;

    /// Total byte count of payload written so far. Caller uses this as the
    /// `pdf_len` value in the frame header.
    fn bytes_written(&self) -> u64;

    /// Optional backend-specific timing metadata from the most recent render.
    fn render_timing(&self) -> Option<PdfRenderTiming> {
        None
    }

    /// Render an entire job. The default impl is a single-call passthrough
    /// (matches `PassthroughXpsWriter`'s contract: write all XPS bytes once,
    /// no per-page semantics). Pdfium overrides this to call `write_page`
    /// `page_count` times so each FixedPage maps to a PDF page.
    ///
    /// `xps_bytes` is the full buffered XPS package; backends that produce
    /// real PDF content (P2-3) will additionally pass per-page slices to
    /// `write_page`. `page_count` comes from `xps::count_pages` upstream;
    /// callers fall back to 1 when probing fails.
    ///
    /// `ticket` carries the user-selected PrintTicket (paper size / etc.).
    /// The pdfium backend uses it as a paper-size fallback when a FixedPage
    /// has no usable Width/Height attributes; the stub passthrough ignores
    /// it because its output is not a real PDF.
    fn render_pages(
        &mut self,
        sink: &mut dyn Write,
        xps_bytes: &[u8],
        _page_count: u32,
        _ticket: &ParsedPrintTicket,
    ) -> FilterResult<()> {
        self.begin(sink)?;
        self.write_page(sink, xps_bytes)?;
        self.end(sink)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PdfRenderTiming {
    pub backend_name: String,
    pub external_tool: Option<String>,
    pub external_exit_code: Option<i32>,
    pub external_stdout_bytes: u64,
    pub external_stderr_bytes: u64,
    pub external_input_write_ms: u64,
    pub external_process_ms: u64,
    pub external_output_read_ms: u64,
    pub external_cleanup_ms: u64,
    pub xps_normalized: bool,
    pub xps_openxps_compat: bool,
    pub xps_clip_removed: bool,
    pub xps_page_scaled: bool,
    pub xps_normalize_ms: u64,
    pub xps_normalized_bytes: Option<u64>,
    pub content_check_source_cjk: u32,
    pub content_check_pdf_cjk: u32,
    pub pages: u32,
    pub fonts_loaded: usize,
    pub parse_ms: u64,
    pub pdfium_acquire_ms: u64,
    pub document_ms: u64,
    pub font_ms: u64,
    pub page_create_ms: u64,
    pub content_ms: u64,
    pub glyph_ms: u64,
    pub image_ms: u64,
    pub stroke_ms: u64,
    pub glyph_runs: usize,
    pub merged_glyph_runs: usize,
    pub text_objects: usize,
    pub image_refs: usize,
    pub stroke_paths: usize,
    pub stroke_groups: usize,
    pub save_ms: u64,
    pub sink_ms: u64,
    pub total_ms: u64,
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
