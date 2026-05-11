//! Resolve `<Glyphs FontUri=…>` against an XPS OPC package and return the
//! raw TrueType bytes ready to feed into `pdfium`'s
//! `load_true_type_from_bytes`.
//!
//! Two formats matter for XPS:
//!
//! * Plain `.ttf` / `.otf` — the part holds raw font bytes; we just return
//!   them.
//! * `.odttf` (Obfuscated OpenType Font, XPS spec §10.1) — same bytes, with
//!   the first 32 bytes XOR-ed against a 16-byte key derived from the part
//!   filename's GUID. We deobfuscate in-place.
//!
//! ODTTF deobfuscation algorithm (XPS spec §10.1.2):
//!
//! 1. Strip surrounding `{` `}` and dashes from the GUID in the filename.
//!    The result is 32 hex characters → 16 bytes.
//! 2. The 16-byte deobfuscation key is the GUID bytes in **reverse** byte
//!    order: `key[i] = guid[15 - i]`.
//! 3. For `i` in `0..32`, `font[i] ^= key[i % 16]`.
//!
//! The result is a valid TrueType / OpenType font binary.
//!
//! ## Why not subset?
//!
//! The plan calls this "font subset embedding". pdfium's
//! `FPDFText_LoadFont` already subsets the font when serializing the
//! document to bytes (it tracks which CIDs each text object references and
//! emits a CFF/CID-keyed subset, not the original TTF). Embedding the full
//! TTF and letting pdfium subset on save is the simpler — and architecture-
//! invariant-friendlier — path. The "subset" claim in the plan is therefore
//! about the **output** PDF, not a manual subset step here.

use std::io::Cursor;

/// XPS font part bytes ready for `load_true_type_from_bytes`. Returns
/// `None` if the URI doesn't match a part in the package or the part isn't
/// a valid font format.
///
/// `font_uri` is taken verbatim from the `<Glyphs FontUri=…>` attribute. In
/// practice XPS always uses package-absolute paths (leading `/`) but we
/// accept both for robustness.
pub fn resolve_font(xps_bytes: &[u8], font_uri: &str) -> Option<Vec<u8>> {
    let entry_path = normalize_uri(font_uri)?;
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;

    let (resolved_path, bytes) = read_font_entry(&mut archive, &entry_path)?;

    if resolved_path.to_ascii_lowercase().ends_with(".odttf") {
        let guid = extract_guid_from_path(&resolved_path)?;
        let key = build_odttf_key(&guid);
        Some(deobfuscate_odttf(bytes, &key))
    } else {
        Some(bytes)
    }
}

fn read_font_entry(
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

/// Convert an XPS FontUri to a ZIP entry path. Package-absolute URIs get the
/// leading `/` stripped; relative URIs are returned as-is.
fn normalize_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.trim_start_matches('/').to_string())
}

/// Extract the 16 GUID bytes from a path like `Resources/Fonts/{GUID}.odttf`
/// or `Resources/Fonts/GUID.odttf`. Returns the raw 16 bytes (no reversal),
/// or `None` if the filename doesn't carry a 32-hex-char GUID.
fn extract_guid_from_path(path: &str) -> Option<[u8; 16]> {
    let filename = path.rsplit('/').next()?;
    let stem = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(filename);
    let cleaned: String = stem.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if cleaned.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        let pair = &cleaned[2 * i..2 * i + 2];
        out[i] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

/// Build the 16-byte XOR key from the GUID by reversing byte order.
fn build_odttf_key(guid: &[u8; 16]) -> [u8; 16] {
    let mut key = [0u8; 16];
    for i in 0..16 {
        key[i] = guid[15 - i];
    }
    key
}

/// XOR the first 32 bytes of `bytes` against `key` (cycling). Returns the
/// resulting buffer; `bytes` is consumed by value to keep call sites cheap.
fn deobfuscate_odttf(mut bytes: Vec<u8>, key: &[u8; 16]) -> Vec<u8> {
    let limit = bytes.len().min(32);
    for i in 0..limit {
        bytes[i] ^= key[i % 16];
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    /// Plain (non-obfuscated) TrueType bytes look like this at the front:
    /// 0x00 0x01 0x00 0x00 — `version 1.0`. Use that as a sentinel so tests
    /// can verify the deobfuscated output starts with it.
    const TTF_HEAD: &[u8] = &[0x00, 0x01, 0x00, 0x00];

    fn synth_font_bytes(len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(len);
        v.extend_from_slice(TTF_HEAD);
        v.extend((4..len).map(|i| (i as u8).wrapping_mul(7)));
        v
    }

    fn obfuscate_for_test(plain: &[u8], guid: &[u8; 16]) -> Vec<u8> {
        let key = build_odttf_key(guid);
        let mut out = plain.to_vec();
        for i in 0..32.min(out.len()) {
            out[i] ^= key[i % 16];
        }
        out
    }

    fn build_xps(font_path: &str, payload: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file(font_path, opts).unwrap();
            zip.write_all(payload).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn extract_guid_with_braces_and_dashes() {
        let g = extract_guid_from_path("Resources/Fonts/{0123456789ABCDEF0123456789ABCDEF}.odttf")
            .unwrap();
        assert_eq!(g[0], 0x01);
        assert_eq!(g[15], 0xEF);
    }

    #[test]
    fn extract_guid_with_dashes() {
        let g =
            extract_guid_from_path("Resources/Fonts/01234567-89AB-CDEF-0123-456789ABCDEF.odttf")
                .unwrap();
        assert_eq!(g[0], 0x01);
        assert_eq!(g[15], 0xEF);
    }

    #[test]
    fn extract_guid_rejects_non_hex() {
        assert!(extract_guid_from_path("Resources/Fonts/notguid.odttf").is_none());
    }

    #[test]
    fn build_key_reverses_byte_order() {
        let g = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ];
        let k = build_odttf_key(&g);
        assert_eq!(k[0], 0xFF);
        assert_eq!(k[15], 0x00);
    }

    #[test]
    fn deobfuscate_round_trip_recovers_plain_bytes() {
        let plain = synth_font_bytes(256);
        let guid = [
            0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC,
            0xDE, 0xF0,
        ];
        let obf = obfuscate_for_test(&plain, &guid);
        let key = build_odttf_key(&guid);
        let recovered = deobfuscate_odttf(obf, &key);
        assert_eq!(recovered, plain);
        assert_eq!(&recovered[..4], TTF_HEAD);
    }

    #[test]
    fn resolve_plain_ttf_returns_bytes_unchanged() {
        let plain = synth_font_bytes(128);
        let xps = build_xps("Resources/Fonts/segoe.ttf", &plain);
        let got = resolve_font(&xps, "/Resources/Fonts/segoe.ttf").unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn resolve_odttf_deobfuscates() {
        let plain = synth_font_bytes(128);
        let guid = [
            0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45,
            0x67, 0x89,
        ];
        let obf = obfuscate_for_test(&plain, &guid);
        let path = "Resources/Fonts/{ABCDEF0123456789ABCDEF0123456789}.odttf";
        let xps = build_xps(path, &obf);
        let got = resolve_font(&xps, &format!("/{}", path)).unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn resolve_relative_parent_font_by_filename() {
        let plain = synth_font_bytes(128);
        let guid = [
            0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45,
            0x67, 0x89,
        ];
        let obf = obfuscate_for_test(&plain, &guid);
        let path = "Documents/1/Resources/Fonts/{ABCDEF0123456789ABCDEF0123456789}.odttf";
        let xps = build_xps(path, &obf);
        let got = resolve_font(
            &xps,
            "../Resources/Fonts/{ABCDEF0123456789ABCDEF0123456789}.odttf",
        )
        .unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn resolve_handles_case_insensitive_path() {
        let plain = synth_font_bytes(64);
        let xps = build_xps("RESOURCES/FONTS/SEGOE.TTF", &plain);
        let got = resolve_font(&xps, "/resources/fonts/segoe.ttf").unwrap();
        assert_eq!(got, plain);
    }

    #[test]
    fn resolve_returns_none_for_missing_part() {
        let xps = build_xps("Resources/Fonts/segoe.ttf", &synth_font_bytes(32));
        assert!(resolve_font(&xps, "/Resources/Fonts/missing.ttf").is_none());
    }

    #[test]
    fn resolve_returns_none_for_garbage_zip() {
        assert!(resolve_font(b"not a zip", "/x.ttf").is_none());
    }

    #[test]
    fn resolve_piecewise_odttf_reassembles_then_deobfuscates() {
        // WPS / Notepad ship `.odttf` parts split into 2 pieces. Verify
        // that the reassembled bytes survive ODTTF deobfuscation, i.e.
        // the XOR is applied to the *concatenated* head, not to each
        // piece independently.
        let plain = synth_font_bytes(128);
        let guid = [
            0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45,
            0x67, 0x89,
        ];
        let obf = obfuscate_for_test(&plain, &guid);
        // Split between byte 16 and the rest so the obfuscated header
        // straddles both pieces and the test would fail if pieces were
        // deobfuscated independently.
        let (head, tail) = obf.split_at(16);
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            let part = "Documents/1/Resources/Fonts/{ABCDEF0123456789ABCDEF0123456789}.odttf";
            zip.start_file(format!("{part}/[0].piece"), opts).unwrap();
            zip.write_all(head).unwrap();
            zip.start_file(format!("{part}/[1].last.piece"), opts)
                .unwrap();
            zip.write_all(tail).unwrap();
            zip.finish().unwrap();
        }
        let got = resolve_font(
            &buf,
            "../Resources/Fonts/{ABCDEF0123456789ABCDEF0123456789}.odttf",
        )
        .expect("font should resolve from pieces");
        assert_eq!(got, plain);
    }
}
