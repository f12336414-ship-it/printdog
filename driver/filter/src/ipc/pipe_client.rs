//! Synchronous Named Pipe client. Connects to the daemon's acceptor and
//! writes a single wire-v1 frame.
//!
//! Why sync (no tokio): filter runs on a spooler-controlled thread, one job
//! at a time. There is no benefit to async, and pulling a runtime into the
//! DLL just inflates load time and binary size.
//!
//! Frame layout MUST match `printdog-wire::frame`. Header / trailer encoding
//! is duplicated here in *byte writes* (not via `encode_frame`) because we
//! deliberately stream the PDF body without ever holding it all in memory.

use crate::core::error::{FilterError, FilterResult};
use printdog_wire::frame::{FrameFlags, HEADER_SIZE, MAGIC, SUPPORTED_VERSION, TRAILER_MAGIC};
use std::io::Write;
use std::time::{Duration, Instant};

/// Default pipe name (must match daemon's
/// `PipeConfig::name_prefix` + `PIPE_VERSION_SUFFIX`). Override via
/// `PRINTDOG_PIPE_NAME` env if the daemon is running with a non-default
/// prefix (test/dev).
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\printdog\spool\v1";
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(50);

#[cfg(windows)]
pub struct PipeClient {
    file: std::fs::File,
    bytes_written: u64,
}

#[cfg(windows)]
impl PipeClient {
    /// Connect with a wait timeout. Uses `CreateFile`-equivalent semantics
    /// via `OpenOptions`. If the pipe is busy, temporarily missing while the
    /// daemon recreates an instance, or mid-restart, spins up to `wait_timeout`
    /// waiting for a slot.
    pub fn connect(pipe_name: &str, wait_timeout: Duration) -> FilterResult<Self> {
        use std::fs::OpenOptions;
        let started = Instant::now();
        let deadline = started + wait_timeout;
        let mut attempts = 0u32;
        loop {
            attempts = attempts.saturating_add(1);
            let result = OpenOptions::new().write(true).read(false).open(pipe_name);
            match result {
                Ok(file) => {
                    return Ok(Self {
                        file,
                        bytes_written: 0,
                    });
                }
                Err(err) if is_transient_pipe_open_error(&err) && Instant::now() < deadline => {
                    std::thread::sleep(CONNECT_RETRY_INTERVAL);
                    continue;
                }
                Err(err) => {
                    return Err(FilterError::PipeUnavailable(format!(
                        "open {pipe_name}: {err}; attempts={attempts}; elapsed_ms={}",
                        started.elapsed().as_millis()
                    )));
                }
            }
        }
    }

    /// Write the 20-byte frame header. `pdf_len` MUST equal the number of
    /// bytes the caller will subsequently `write_pdf_chunk` before
    /// `write_trailer`.
    pub fn write_header(
        &mut self,
        flags: FrameFlags,
        ticket_len: u32,
        pdf_len: u64,
    ) -> FilterResult<()> {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        buf[4..6].copy_from_slice(&SUPPORTED_VERSION.to_be_bytes());
        buf[6..8].copy_from_slice(&flags.bits().to_be_bytes());
        buf[8..12].copy_from_slice(&ticket_len.to_be_bytes());
        buf[12..20].copy_from_slice(&pdf_len.to_be_bytes());
        self.write_all(&buf)
    }

    /// Write the ticket JSON bytes (already UTF-8 encoded by caller).
    pub fn write_ticket(&mut self, ticket_json: &[u8]) -> FilterResult<()> {
        self.write_all(ticket_json)
    }

    /// Stream a chunk of the PDF body. Caller decides chunk size (typically
    /// 64 KiB). Daemon's frame parser reads exactly `pdf_len` bytes; over /
    /// under flow corrupts the trailer check.
    pub fn write_pdf_chunk(&mut self, chunk: &[u8]) -> FilterResult<()> {
        self.write_all(chunk)
    }

    /// Final trailer magic. Daemon refuses the frame without it.
    pub fn write_trailer(&mut self) -> FilterResult<()> {
        self.write_all(&TRAILER_MAGIC.to_be_bytes())
    }

    /// Total bytes written, for perf logging.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    fn write_all(&mut self, buf: &[u8]) -> FilterResult<()> {
        self.file
            .write_all(buf)
            .map_err(|err| FilterError::PipeUnavailable(format!("pipe write: {err}")))?;
        self.bytes_written += buf.len() as u64;
        Ok(())
    }
}

fn is_transient_pipe_open_error(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(
            2   // ERROR_FILE_NOT_FOUND: acceptor has no live instance yet.
            | 3   // ERROR_PATH_NOT_FOUND: daemon/pipe namespace is mid-restart.
            | 109 // ERROR_BROKEN_PIPE: connected to a dying instance.
            | 231 // ERROR_PIPE_BUSY: all instances are occupied.
            | 232 // ERROR_NO_DATA: server side closed during connect.
            | 233 // ERROR_PIPE_NOT_CONNECTED: transient server disconnect.
        )
    )
}

#[cfg(windows)]
impl std::io::Write for PipeClient {
    /// Lets `PdfWriter` implementations stream bytes through the pipe via the
    /// generic `&mut dyn Write` sink without knowing about PipeClient. P2-1
    /// refactor: writers no longer hold the pipe directly; the orchestration
    /// (filter.rs) hands them a `Write` reference each call.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

#[cfg(windows)]
impl Drop for PipeClient {
    fn drop(&mut self) {
        // Flush; ignore errors — at this point we're either in a happy path
        // (caller already finished writing) or an error path (file will be
        // closed by std::fs::File's own Drop).
        let _ = self.file.flush();
    }
}

/// Stub for non-Windows so `cargo check` works on Linux/macOS (filter is
/// Windows-only at runtime, but the workspace build should still be sane).
#[cfg(not(windows))]
pub struct PipeClient;

#[cfg(not(windows))]
impl PipeClient {
    pub fn connect(_pipe_name: &str, _wait_timeout: Duration) -> FilterResult<Self> {
        Err(FilterError::PipeUnavailable(
            "Named Pipes are only available on Windows".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn transient_pipe_open_errors_are_retryable() {
        for code in [2, 3, 109, 231, 232, 233] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(is_transient_pipe_open_error(&err), "code {code}");
        }
        let denied = std::io::Error::from_raw_os_error(5);
        assert!(!is_transient_pipe_open_error(&denied));
    }

    /// Verifies the on-the-wire bytes the filter will emit, decoupled from
    /// any pipe connection. Encodes a header into a `Cursor` and asserts the
    /// 20 bytes match the wire spec.
    #[test]
    fn header_layout_matches_wire_spec() {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&MAGIC.to_be_bytes());
        buf[4..6].copy_from_slice(&SUPPORTED_VERSION.to_be_bytes());
        buf[6..8].copy_from_slice(&FrameFlags::empty().bits().to_be_bytes());
        buf[8..12].copy_from_slice(&123u32.to_be_bytes());
        buf[12..20].copy_from_slice(&456u64.to_be_bytes());

        // Round-trip via the daemon-side reader.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut cursor = Cursor::new(buf.to_vec());
            let header = printdog_wire::frame::read_header(&mut cursor)
                .await
                .unwrap();
            assert_eq!(header.ticket_len, 123);
            assert_eq!(header.pdf_len, 456);
            assert!(header.flags.is_empty());
        });
    }

    #[test]
    fn trailer_byte_order_matches() {
        let bytes = TRAILER_MAGIC.to_be_bytes();
        assert_eq!(bytes, [0xE0, 0xF1, 0xF2, 0xF3]);
    }
}
