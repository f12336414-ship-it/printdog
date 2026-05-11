//! Resolve `<ImageBrush ImageSource=…>` against an XPS OPC package and
//! return the raw image bytes plus a detected format (JPEG / PNG / other).
//!
//! The renderer uses this to feed pdfium's JPEG passthrough API directly
//! when it can, avoiding a decode + reencode cycle. PNG and other formats
//! get decoded once via the `image` crate (pulled in transitively by
//! `pdfium-render`'s `image` feature) and embedded as flate-compressed
//! bitmaps — that's not byte-passthrough, but it's a single decode and the
//! resulting PDF stays smaller than the XPS in the JPEG-heavy print path.

use std::io::Cursor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Png,
    Other,
}

#[derive(Debug, Clone)]
pub struct ResolvedImage {
    pub bytes: Vec<u8>,
    pub format: ImageFormat,
}

/// Pull image bytes out of an XPS OPC package. Returns `None` when the URI
/// doesn't match a part or the bytes can't be read.
pub fn resolve_image(xps_bytes: &[u8], image_uri: &str) -> Option<ResolvedImage> {
    let entry_path = normalize_uri(image_uri)?;
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;

    let (resolved_path, bytes) = read_image_entry(&mut archive, &entry_path)?;
    let format = detect_format(&bytes, &resolved_path);
    Some(ResolvedImage { bytes, format })
}

fn read_image_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    entry_path: &str,
) -> Option<(String, Vec<u8>)> {
    if let Some(bytes) = crate::xps::opc::read_archive_entry(archive, entry_path) {
        return Some((entry_path.to_string(), bytes));
    }

    let target_filename = entry_path.rsplit('/').next()?.to_ascii_lowercase();
    let mut idx = None;
    for i in 0..archive.len() {
        let matches = archive
            .by_index(i)
            .ok()
            .map(|e| {
                e.name()
                    .rsplit('/')
                    .next()
                    .map(|name| name.to_ascii_lowercase() == target_filename)
                    .unwrap_or(false)
            })
            .unwrap_or(false);
        if matches {
            idx = Some(i);
            break;
        }
    }

    let mut entry = archive.by_index(idx?).ok()?;
    let actual_path = entry.name().to_string();
    let mut buf = Vec::with_capacity(entry.size() as usize);
    use std::io::Read;
    entry.read_to_end(&mut buf).ok()?;
    Some((actual_path, buf))
}

fn normalize_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.trim_start_matches('/').to_string())
}

/// Sniff the first few bytes; fall back to the URI extension. Magic-byte
/// detection beats extension because XPS sometimes uses `.tif` for JPEGs
/// (rare but observed in producer output).
fn detect_format(bytes: &[u8], uri: &str) -> ImageFormat {
    if bytes.len() >= 3 && &bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return ImageFormat::Jpeg;
    }
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return ImageFormat::Png;
    }
    let lower = uri.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        ImageFormat::Jpeg
    } else if lower.ends_with(".png") {
        ImageFormat::Png
    } else {
        ImageFormat::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn build_xps_with_image(path: &str, bytes: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file(path, opts).unwrap();
            zip.write_all(bytes).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn detect_jpeg_by_magic() {
        assert_eq!(
            detect_format(&[0xFF, 0xD8, 0xFF, 0xE0], "x"),
            ImageFormat::Jpeg
        );
    }

    #[test]
    fn detect_png_by_magic() {
        assert_eq!(
            detect_format(b"\x89PNG\r\n\x1a\nrest", "anything.bin"),
            ImageFormat::Png
        );
    }

    #[test]
    fn detect_png_by_extension_when_magic_missing() {
        assert_eq!(
            detect_format(&[0u8; 4], "Resources/Images/x.png"),
            ImageFormat::Png
        );
    }

    #[test]
    fn detect_unknown_when_no_signal() {
        assert_eq!(detect_format(&[0u8; 4], "x.bin"), ImageFormat::Other);
    }

    #[test]
    fn resolve_jpeg_round_trip() {
        let payload = vec![0xFF, 0xD8, 0xFF, 0xE0, 0xAA, 0xBB];
        let xps = build_xps_with_image("Resources/Images/0.jpg", &payload);
        let got = resolve_image(&xps, "/Resources/Images/0.jpg").unwrap();
        assert_eq!(got.format, ImageFormat::Jpeg);
        assert_eq!(got.bytes, payload);
    }

    #[test]
    fn resolve_handles_case_insensitive_path() {
        let payload = vec![0xFF, 0xD8, 0xFF, 0xE0];
        let xps = build_xps_with_image("RESOURCES/IMAGES/0.JPG", &payload);
        let got = resolve_image(&xps, "/resources/images/0.jpg").unwrap();
        assert_eq!(got.bytes, payload);
    }

    #[test]
    fn resolve_returns_none_for_missing_part() {
        let xps = build_xps_with_image("Resources/Images/0.jpg", &[0xFF, 0xD8, 0xFF, 0xE0]);
        assert!(resolve_image(&xps, "/Resources/Images/missing.jpg").is_none());
    }

    #[test]
    fn resolve_relative_parent_image_by_filename() {
        let payload = vec![0xFF, 0xD8, 0xFF, 0xE0, 0xAA, 0xBB];
        let xps = build_xps_with_image("Documents/1/Resources/Images/1.JPG", &payload);
        let got = resolve_image(&xps, "../Resources/Images/1.JPG").unwrap();
        assert_eq!(got.format, ImageFormat::Jpeg);
        assert_eq!(got.bytes, payload);
    }

    #[test]
    fn resolve_piecewise_jpeg_concatenates_pieces() {
        // WPS / Chrome ship `Resources/Images/1.JPG` as two pieces. Verify
        // we get the full JPEG back so the magic-byte sniffer recognises
        // it and pdfium can ingest it.
        let payload = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00,
            0x00, 0xFF, 0xD9,
        ];
        let (head, tail) = payload.split_at(8);
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Resources/Images/1.JPG/[0].piece", opts)
                .unwrap();
            zip.write_all(head).unwrap();
            zip.start_file("Documents/1/Resources/Images/1.JPG/[1].last.piece", opts)
                .unwrap();
            zip.write_all(tail).unwrap();
            zip.finish().unwrap();
        }
        let got = resolve_image(&buf, "../Resources/Images/1.JPG").expect("image from pieces");
        assert_eq!(got.format, ImageFormat::Jpeg);
        assert_eq!(got.bytes, payload);
    }
}
