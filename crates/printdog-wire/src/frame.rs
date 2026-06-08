//! Wire protocol v1 between the v4 Render Filter and the daemon.
//!
//! Frame layout (all multi-byte integers big-endian):
//!
//! ```text
//! [magic:u32 = 0x50440001 ("PD\0\x01")]
//! [version:u16 = 1]
//! [flags:u16]
//! [ticket_len:u32]
//! [pdf_len:u64]
//! [ticket_json: ticket_len bytes, UTF-8]
//! [pdf_bytes:   pdf_len bytes]
//! [trailer_magic:u32 = 0xE0F1F2F3]
//! ```
//!
//! Versioning: `version` MUST be checked. Reject anything other than 1 in v1.0.
//! Adding a field to the header is a new version; reordering is a new version.
//!
//! Backpressure: callers stream the PDF bytes into a `Writer` of their choice
//! (typically a tmp file). This module never buffers the PDF in memory.

use std::io;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: u32 = 0x5044_0001;
pub const TRAILER_MAGIC: u32 = 0xE0F1_F2F3;
pub const SUPPORTED_VERSION: u16 = 1;
pub const HEADER_SIZE: usize = 4 + 2 + 2 + 4 + 8;
pub const TRAILER_SIZE: usize = 4;

/// Streaming chunk size for PDF copy. 64 KiB keeps memory flat and matches
/// typical pipe buffer sizes.
const PDF_COPY_CHUNK: usize = 64 * 1024;

bitflags::bitflags! {
    /// Frame-level flags. Unused bits MUST be zero.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FrameFlags: u16 {
        /// Filter aborts this job. `pdf_len` must be 0; `ticket_json` may carry a reason.
        const ABORT      = 0b0000_0001;
        /// Reserved for future partial-frame streaming. Currently rejected.
        const PARTIAL    = 0b0000_0010;
        /// Reserved for future per-frame compression. Currently rejected.
        const COMPRESSED = 0b0000_0100;
        /// Structured log metadata frame. `pdf_len` must be 0; `ticket_json` carries the log JSON.
        const LOG        = 0b0000_1000;
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FrameLimits {
    pub max_ticket_bytes: u32,
    pub max_pdf_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameHeader {
    /// Validated against `SUPPORTED_VERSION` in `read_header`. Kept on the
    /// header so future log lines / `/metrics` can surface protocol drift.
    #[allow(dead_code)]
    pub version: u16,
    pub flags: FrameFlags,
    pub ticket_len: u32,
    pub pdf_len: u64,
}

#[derive(Debug)]
pub enum FrameError {
    BadMagic { got: u32 },
    UnsupportedVersion(u16),
    UnsupportedFlags(u16),
    TicketTooLarge { len: u32, limit: u32 },
    PdfTooLarge { len: u64, limit: u64 },
    AbortWithBody { pdf_len: u64 },
    LogWithBody { pdf_len: u64 },
    BadTrailer { got: u32 },
    TruncatedTicket { expected: u32, got: u64 },
    TruncatedPdf { expected: u64, got: u64 },
    Utf8(std::string::FromUtf8Error),
    Io(io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadMagic { got } => write!(f, "bad frame magic: got 0x{got:08X}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported wire version: {v}"),
            Self::UnsupportedFlags(bits) => {
                write!(f, "unsupported flag bits set: 0x{bits:04X}")
            }
            Self::TicketTooLarge { len, limit } => {
                write!(f, "ticket {len} bytes exceeds limit {limit}")
            }
            Self::PdfTooLarge { len, limit } => {
                write!(f, "pdf {len} bytes exceeds limit {limit}")
            }
            Self::AbortWithBody { pdf_len } => {
                write!(f, "abort frame must have empty pdf, got {pdf_len} bytes")
            }
            Self::LogWithBody { pdf_len } => {
                write!(f, "log frame must have empty pdf, got {pdf_len} bytes")
            }
            Self::BadTrailer { got } => write!(f, "bad trailer magic: got 0x{got:08X}"),
            Self::TruncatedTicket { expected, got } => {
                write!(f, "ticket truncated: expected {expected} bytes, got {got}")
            }
            Self::TruncatedPdf { expected, got } => {
                write!(f, "pdf truncated: expected {expected} bytes, got {got}")
            }
            Self::Utf8(err) => write!(f, "ticket json is not valid utf-8: {err}"),
            Self::Io(err) => write!(f, "io error: {err}"),
        }
    }
}

impl std::error::Error for FrameError {}

impl From<io::Error> for FrameError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<std::string::FromUtf8Error> for FrameError {
    fn from(err: std::string::FromUtf8Error) -> Self {
        Self::Utf8(err)
    }
}

/// Reads and validates the fixed 20-byte header. Does NOT enforce length caps;
/// caller validates against `FrameLimits` before allocating buffers.
pub async fn read_header<R>(reader: &mut R) -> Result<FrameHeader, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; HEADER_SIZE];
    reader.read_exact(&mut buf).await?;

    let magic = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != MAGIC {
        return Err(FrameError::BadMagic { got: magic });
    }
    let version = u16::from_be_bytes([buf[4], buf[5]]);
    if version != SUPPORTED_VERSION {
        return Err(FrameError::UnsupportedVersion(version));
    }
    let flags_bits = u16::from_be_bytes([buf[6], buf[7]]);
    let flags =
        FrameFlags::from_bits(flags_bits).ok_or(FrameError::UnsupportedFlags(flags_bits))?;
    if flags.contains(FrameFlags::PARTIAL) || flags.contains(FrameFlags::COMPRESSED) {
        return Err(FrameError::UnsupportedFlags(flags_bits));
    }
    let ticket_len = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let pdf_len = u64::from_be_bytes([
        buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
    ]);
    if flags.contains(FrameFlags::ABORT) && pdf_len != 0 {
        return Err(FrameError::AbortWithBody { pdf_len });
    }
    if flags.contains(FrameFlags::LOG) && pdf_len != 0 {
        return Err(FrameError::LogWithBody { pdf_len });
    }
    Ok(FrameHeader {
        version,
        flags,
        ticket_len,
        pdf_len,
    })
}

/// Reads `ticket_len` bytes into a UTF-8 String, after validating the cap.
/// Ticket payload is small (KB) so it is safe to buffer in memory.
pub async fn read_ticket<R>(
    reader: &mut R,
    header: &FrameHeader,
    limits: &FrameLimits,
) -> Result<String, FrameError>
where
    R: AsyncRead + Unpin,
{
    if header.ticket_len > limits.max_ticket_bytes {
        return Err(FrameError::TicketTooLarge {
            len: header.ticket_len,
            limit: limits.max_ticket_bytes,
        });
    }
    let mut buf = vec![0u8; header.ticket_len as usize];
    if !buf.is_empty() {
        match reader.read_exact(&mut buf).await {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(FrameError::TruncatedTicket {
                    expected: header.ticket_len,
                    got: 0,
                });
            }
            Err(err) => return Err(err.into()),
        }
    }
    let json = String::from_utf8(buf)?;
    Ok(json)
}

/// Reads and discards `ticket_len` bytes after validating the cap.
///
/// This is used for optional log frames where the daemon must consume the wire
/// payload but should not allocate a JSON string or parse it.
pub async fn discard_ticket<R>(
    reader: &mut R,
    header: &FrameHeader,
    limits: &FrameLimits,
) -> Result<(), FrameError>
where
    R: AsyncRead + Unpin,
{
    if header.ticket_len > limits.max_ticket_bytes {
        return Err(FrameError::TicketTooLarge {
            len: header.ticket_len,
            limit: limits.max_ticket_bytes,
        });
    }
    let mut remaining = header.ticket_len as u64;
    let mut buf = [0_u8; 8192];
    let mut read = 0_u64;
    while remaining > 0 {
        let chunk_len = remaining.min(buf.len() as u64) as usize;
        let n = reader.read(&mut buf[..chunk_len]).await?;
        if n == 0 {
            return Err(FrameError::TruncatedTicket {
                expected: header.ticket_len,
                got: read,
            });
        }
        read += n as u64;
        remaining -= n as u64;
    }
    Ok(())
}

/// Streams `pdf_len` bytes from `reader` into `writer`, in 64 KiB chunks.
/// Enforces the cap before reading anything.
///
/// Caller is responsible for fsync/flush on the writer after this returns.
pub async fn read_pdf_into<R, W>(
    reader: &mut R,
    pdf_len: u64,
    writer: &mut W,
    limits: &FrameLimits,
) -> Result<u64, FrameError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    if pdf_len > limits.max_pdf_bytes {
        return Err(FrameError::PdfTooLarge {
            len: pdf_len,
            limit: limits.max_pdf_bytes,
        });
    }
    if pdf_len == 0 {
        return Ok(0);
    }
    let mut remaining = pdf_len;
    let mut buf = vec![0u8; PDF_COPY_CHUNK.min(pdf_len as usize)];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let slice = &mut buf[..want];
        let read = reader.read(slice).await?;
        if read == 0 {
            return Err(FrameError::TruncatedPdf {
                expected: pdf_len,
                got: pdf_len - remaining,
            });
        }
        writer.write_all(&slice[..read]).await?;
        remaining -= read as u64;
    }
    Ok(pdf_len)
}

/// Reads and validates the trailing magic. Defends against silent truncation
/// (e.g., pipe peer drops mid-PDF and we still happen to have read pdf_len bytes).
pub async fn read_trailer<R>(reader: &mut R) -> Result<(), FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; TRAILER_SIZE];
    reader.read_exact(&mut buf).await?;
    let got = u32::from_be_bytes(buf);
    if got != TRAILER_MAGIC {
        return Err(FrameError::BadTrailer { got });
    }
    Ok(())
}

/// Encodes a complete frame to a Vec. Used by tests and the mock filter.
/// Production filter writes header / ticket / pdf / trailer separately
/// without ever holding the full PDF in memory.
#[allow(dead_code)]
pub fn encode_frame(ticket_json: &str, pdf_bytes: &[u8], flags: FrameFlags) -> Vec<u8> {
    let ticket_bytes = ticket_json.as_bytes();
    let mut out =
        Vec::with_capacity(HEADER_SIZE + ticket_bytes.len() + pdf_bytes.len() + TRAILER_SIZE);
    out.extend_from_slice(&MAGIC.to_be_bytes());
    out.extend_from_slice(&SUPPORTED_VERSION.to_be_bytes());
    out.extend_from_slice(&flags.bits().to_be_bytes());
    out.extend_from_slice(&(ticket_bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&(pdf_bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(ticket_bytes);
    out.extend_from_slice(pdf_bytes);
    out.extend_from_slice(&TRAILER_MAGIC.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn limits(max_ticket: u32, max_pdf: u64) -> FrameLimits {
        FrameLimits {
            max_ticket_bytes: max_ticket,
            max_pdf_bytes: max_pdf,
        }
    }

    async fn decode_full(
        bytes: &[u8],
        limits: &FrameLimits,
    ) -> Result<(FrameHeader, String, Vec<u8>), FrameError> {
        let mut cursor = Cursor::new(bytes.to_vec());
        let header = read_header(&mut cursor).await?;
        let ticket = read_ticket(&mut cursor, &header, limits).await?;
        let mut pdf = Vec::new();
        read_pdf_into(&mut cursor, header.pdf_len, &mut pdf, limits).await?;
        read_trailer(&mut cursor).await?;
        Ok((header, ticket, pdf))
    }

    #[tokio::test]
    async fn roundtrip_basic_frame() {
        let ticket = r#"{"version":1,"job_uuid":"abc"}"#;
        let pdf = b"%PDF-1.7\n...body...\n%%EOF";
        let bytes = encode_frame(ticket, pdf, FrameFlags::empty());
        let (header, decoded_ticket, decoded_pdf) =
            decode_full(&bytes, &limits(4096, 4096)).await.unwrap();
        assert_eq!(header.version, 1);
        assert_eq!(header.flags, FrameFlags::empty());
        assert_eq!(header.ticket_len as usize, ticket.len());
        assert_eq!(header.pdf_len as usize, pdf.len());
        assert_eq!(decoded_ticket, ticket);
        assert_eq!(decoded_pdf, pdf);
    }

    #[tokio::test]
    async fn roundtrip_abort_frame() {
        let ticket = r#"{"version":1,"job_uuid":"abc","reason":"oom"}"#;
        let bytes = encode_frame(ticket, &[], FrameFlags::ABORT);
        let (header, _, decoded_pdf) = decode_full(&bytes, &limits(4096, 4096)).await.unwrap();
        assert!(header.flags.contains(FrameFlags::ABORT));
        assert_eq!(header.pdf_len, 0);
        assert!(decoded_pdf.is_empty());
    }

    #[tokio::test]
    async fn discards_ticket_without_decoding_text() {
        let ticket = r#"{"level":"INFO","message":"filter print job timing"}"#;
        let bytes = encode_frame(ticket, &[], FrameFlags::LOG);
        let mut cursor = Cursor::new(bytes);
        let header = read_header(&mut cursor).await.unwrap();

        discard_ticket(&mut cursor, &header, &limits(4096, 4096))
            .await
            .unwrap();
        read_trailer(&mut cursor).await.unwrap();
    }

    #[tokio::test]
    async fn rejects_bad_magic() {
        let mut bytes = encode_frame("{}", b"x", FrameFlags::empty());
        bytes[0] = 0; // corrupt magic
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(matches!(err, FrameError::BadMagic { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn rejects_unsupported_version() {
        let mut bytes = encode_frame("{}", b"x", FrameFlags::empty());
        bytes[4] = 0;
        bytes[5] = 99;
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, FrameError::UnsupportedVersion(99)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_unknown_flag_bits() {
        let mut bytes = encode_frame("{}", b"x", FrameFlags::empty());
        bytes[6] = 0x80; // a reserved bit
        bytes[7] = 0x00;
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, FrameError::UnsupportedFlags(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_partial_or_compressed_flag_in_v1() {
        let bytes = encode_frame("{}", b"x", FrameFlags::PARTIAL);
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, FrameError::UnsupportedFlags(_)),
            "got {err:?}"
        );

        let bytes = encode_frame("{}", b"x", FrameFlags::COMPRESSED);
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, FrameError::UnsupportedFlags(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_abort_with_body() {
        let bytes = encode_frame("{}", b"unexpected", FrameFlags::ABORT);
        let mut cursor = Cursor::new(bytes);
        let err = read_header(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, FrameError::AbortWithBody { pdf_len: 10 }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_ticket_before_buffering() {
        let big_ticket = "x".repeat(2048);
        let bytes = encode_frame(&big_ticket, b"", FrameFlags::empty());
        let mut cursor = Cursor::new(bytes);
        let header = read_header(&mut cursor).await.unwrap();
        let err = read_ticket(&mut cursor, &header, &limits(1024, 1024))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FrameError::TicketTooLarge { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_pdf_before_streaming() {
        let pdf = vec![0u8; 4096];
        let bytes = encode_frame("{}", &pdf, FrameFlags::empty());
        let mut cursor = Cursor::new(bytes);
        let header = read_header(&mut cursor).await.unwrap();
        let _ = read_ticket(&mut cursor, &header, &limits(64, 1024))
            .await
            .unwrap();
        let mut sink = Vec::new();
        let err = read_pdf_into(&mut cursor, header.pdf_len, &mut sink, &limits(64, 1024))
            .await
            .unwrap_err();
        assert!(matches!(err, FrameError::PdfTooLarge { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn detects_pdf_truncation() {
        let mut bytes = encode_frame("{}", b"abcdefghij", FrameFlags::empty());
        // chop off some bytes from the PDF area + trailer
        bytes.truncate(HEADER_SIZE + 2 + 5); // ticket="{}" so ticket_len=2; only 5 PDF bytes left
        let mut cursor = Cursor::new(bytes);
        let header = read_header(&mut cursor).await.unwrap();
        let _ = read_ticket(&mut cursor, &header, &limits(64, 64))
            .await
            .unwrap();
        let mut sink = Vec::new();
        let err = read_pdf_into(&mut cursor, header.pdf_len, &mut sink, &limits(64, 64))
            .await
            .unwrap_err();
        assert!(
            matches!(err, FrameError::TruncatedPdf { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn detects_bad_trailer() {
        let mut bytes = encode_frame("{}", b"x", FrameFlags::empty());
        let trailer_pos = bytes.len() - TRAILER_SIZE;
        bytes[trailer_pos] = 0; // corrupt trailer
        let err = decode_full(&bytes, &limits(64, 64)).await.unwrap_err();
        assert!(matches!(err, FrameError::BadTrailer { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn detects_non_utf8_ticket() {
        let pdf: Vec<u8> = vec![];
        let mut bytes = encode_frame("xx", &pdf, FrameFlags::empty());
        // overwrite ticket bytes with invalid UTF-8 (start byte without continuation)
        let ticket_pos = HEADER_SIZE;
        bytes[ticket_pos] = 0xC3;
        bytes[ticket_pos + 1] = 0x28;
        let err = decode_full(&bytes, &limits(64, 64)).await.unwrap_err();
        assert!(matches!(err, FrameError::Utf8(_)), "got {err:?}");
    }
}
