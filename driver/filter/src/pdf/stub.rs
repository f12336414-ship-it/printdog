//! `PassthroughXpsWriter`: P1 stand-in for the real PDF writer.
//!
//! Writes raw XPS page bytes straight to whatever `Write` sink the caller
//! hands us (in production: a `PipeClient`; in tests: a `Vec<u8>`). The
//! daemon stores the bytes as if they were PDF; opening the resulting file
//! in a PDF viewer will fail, but everything *upstream* of "PDF generation"
//! can be verified — install, spooler routing, filter loading, ResourceGuard
//! caps, pipe ACLs, frame parsing, JobService persistence.
//!
//! P2-2 will pick `PdfiumWriter` at runtime; this stub stays as a fallback
//! for environments where `pdfium.dll` is unavailable.

use crate::core::error::{FilterError, FilterResult};
use crate::pdf::PdfWriter;
use std::io::Write;

#[derive(Default)]
pub struct PassthroughXpsWriter {
    bytes_written: u64,
}

impl PassthroughXpsWriter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PdfWriter for PassthroughXpsWriter {
    fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        // No header — XPS is its own format. The daemon will store this file
        // at <storage>/jobs/<id>/v4-document.pdf. Opening it as a PDF will
        // fail; that's expected for P1.
        Ok(())
    }

    fn write_page(&mut self, sink: &mut dyn Write, xps_page_bytes: &[u8]) -> FilterResult<()> {
        sink.write_all(xps_page_bytes)
            .map_err(|e| FilterError::PipeUnavailable(format!("sink write: {e}")))?;
        self.bytes_written += xps_page_bytes.len() as u64;
        Ok(())
    }

    fn end(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}
