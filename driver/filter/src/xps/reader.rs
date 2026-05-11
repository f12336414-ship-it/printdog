//! P1 XPS passthrough reader.
//!
//! Streams the spooler-provided XPS input as opaque bytes. Backed by any
//! `std::io::Read`, so unit tests can feed in a Cursor and integration with
//! real `IPrintReadStream` is just a thin adapter (added when filter.rs is
//! wired to the COM interface).
//!
//! Architecture invariant 1 (no buffering full payload): we read and forward
//! in fixed chunks, never accumulating.

use crate::core::error::FilterResult;
use crate::core::resource_guard::ResourceGuard;
use crate::pdf::PdfWriter;
use std::io::{Read, Write};

/// Default streaming chunk size. 64 KiB matches `printdog-wire`'s
/// PDF_COPY_CHUNK on the daemon side, so we move the same granularity end
/// to end.
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;

pub struct XpsPassthroughReader<R: Read> {
    inner: R,
}

impl<R: Read> XpsPassthroughReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Stream the entire XPS input through `writer`, accounting one
    /// "page" per chunk of input as a coarse approximation. Real per-page
    /// accounting comes in P2 with the OPC parser.
    ///
    /// Returns the total bytes streamed.
    pub fn stream_into<W: PdfWriter>(
        &mut self,
        writer: &mut W,
        sink: &mut dyn Write,
        guard: &ResourceGuard,
    ) -> FilterResult<u64> {
        writer.begin(sink)?;
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        let mut total: u64 = 0;
        loop {
            let n = self.inner.read(&mut buf)?;
            if n == 0 {
                break;
            }
            // Coarse page accounting until P2's real page iterator lands.
            // 1 chunk ≈ 1 page; bounds the cap reasonably for big jobs.
            guard.account_page()?;
            guard.check_rss_periodic()?;
            writer.write_page(sink, &buf[..n])?;
            total += n as u64;
        }
        writer.end(sink)?;
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::resource_guard::{ResourceGuard, ResourceLimits};
    use std::io::Cursor;

    /// In-memory PdfWriter for tests — counts bytes it pushes through the
    /// caller-supplied sink. Mirrors the real writers' "writer holds no
    /// sink" invariant from the P2-1 refactor.
    struct CountingWriter {
        bytes: u64,
    }
    impl PdfWriter for CountingWriter {
        fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
            Ok(())
        }
        fn write_page(&mut self, sink: &mut dyn Write, b: &[u8]) -> FilterResult<()> {
            sink.write_all(b).unwrap();
            self.bytes += b.len() as u64;
            Ok(())
        }
        fn end(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
            Ok(())
        }
        fn bytes_written(&self) -> u64 {
            self.bytes
        }
    }

    fn loose_limits() -> ResourceLimits {
        ResourceLimits {
            max_pages_per_job: u32::MAX,
            max_image_decode_bytes: u64::MAX,
            max_filter_rss_bytes: u64::MAX,
        }
    }

    #[test]
    fn streams_input_unchanged() {
        let input = b"hello, world. this is some XPS-like bytes.".to_vec();
        let mut reader = XpsPassthroughReader::new(Cursor::new(input.clone()));
        let mut writer = CountingWriter { bytes: 0 };
        let mut sink: Vec<u8> = Vec::new();
        let guard = ResourceGuard::new(loose_limits());
        let total = reader.stream_into(&mut writer, &mut sink, &guard).unwrap();
        assert_eq!(total as usize, input.len());
        assert_eq!(sink, input);
    }

    #[test]
    fn page_cap_aborts_streaming() {
        // STREAM_CHUNK_BYTES is 64 KiB. Make input that needs 3 chunks; cap
        // at 2 pages.
        let big = vec![0xAB; STREAM_CHUNK_BYTES * 3];
        let mut reader = XpsPassthroughReader::new(Cursor::new(big));
        let mut writer = CountingWriter { bytes: 0 };
        let mut sink: Vec<u8> = Vec::new();
        let guard = ResourceGuard::new(ResourceLimits {
            max_pages_per_job: 2,
            max_image_decode_bytes: u64::MAX,
            max_filter_rss_bytes: u64::MAX,
        });
        let err = reader
            .stream_into(&mut writer, &mut sink, &guard)
            .unwrap_err();
        assert!(matches!(
            err,
            crate::core::error::FilterError::ResourceExceeded(_)
        ));
    }
}
