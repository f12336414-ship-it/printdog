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

/// Horizontal glyph metrics parsed from a font's `hmtx` table.
///
/// XPS `<Glyphs Indices=…>` entries may omit the advance for a glyph, which
/// means "use the font's own advance". pdfium honours that internally when
/// it lays out a whole run, but it doesn't *expose* per-glyph advances for
/// fonts loaded from bytes — so for runs we place glyph-by-glyph (to honour
/// the *explicit* advances) we recover the omitted ones straight from the
/// font binary here.
#[derive(Debug, Clone)]
pub struct FontMetrics {
    units_per_em: u16,
    /// `advanceWidth` per glyph, in font design units. `numberOfHMetrics`
    /// long; glyph ids beyond it share the last entry's advance (the sfnt
    /// `hmtx` monospace-tail convention).
    advances: Vec<u16>,
}

impl FontMetrics {
    /// Advance width of `glyph_id` as a fraction of the em square, e.g.
    /// `1.0` for a full-width CJK glyph. `None` if metrics are unusable.
    pub fn advance_em(&self, glyph_id: u16) -> Option<f32> {
        if self.advances.is_empty() || self.units_per_em == 0 {
            return None;
        }
        let idx = (glyph_id as usize).min(self.advances.len() - 1);
        Some(self.advances[idx] as f32 / self.units_per_em as f32)
    }
}

/// Parse the `head` / `hhea` / `hmtx` tables of an sfnt font (TrueType or
/// CFF/OpenType) into a [`FontMetrics`]. Returns `None` for TrueType
/// Collections or any malformed/short table directory — callers then fall
/// back to whole-run layout.
pub fn parse_font_metrics(bytes: &[u8]) -> Option<FontMetrics> {
    let rd_u16 = |o: usize| -> Option<u16> {
        bytes
            .get(o..o + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    let rd_u32 = |o: usize| -> Option<u32> {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    };

    // A TrueType Collection ("ttcf") wraps multiple fonts; not produced by
    // XPS ODTTF embedding, so we don't attempt it.
    if bytes.get(0..4) == Some(b"ttcf") {
        return None;
    }

    let num_tables = rd_u16(4)? as usize;
    let mut head_off = None;
    let mut hhea_off = None;
    let mut hmtx_off = None;
    for i in 0..num_tables {
        let rec = 12 + i * 16;
        let tag = bytes.get(rec..rec + 4)?;
        let off = rd_u32(rec + 8)? as usize;
        match tag {
            b"head" => head_off = Some(off),
            b"hhea" => hhea_off = Some(off),
            b"hmtx" => hmtx_off = Some(off),
            _ => {}
        }
    }

    // head.unitsPerEm is at byte 18; hhea.numberOfHMetrics at byte 34.
    let units_per_em = rd_u16(head_off? + 18)?;
    let num_h_metrics = rd_u16(hhea_off? + 34)? as usize;
    let hmtx = hmtx_off?;

    // hmtx is `numberOfHMetrics` longHorMetric records: u16 advance, i16 lsb.
    let mut advances = Vec::with_capacity(num_h_metrics);
    for i in 0..num_h_metrics {
        advances.push(rd_u16(hmtx + i * 4)?);
    }
    if advances.is_empty() || units_per_em == 0 {
        return None;
    }
    Some(FontMetrics {
        units_per_em,
        advances,
    })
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
    fn parse_font_metrics_reads_advances() {
        fn put_rec(buf: &mut [u8], idx: usize, tag: &[u8; 4], off: usize, len: usize) {
            let r = 12 + idx * 16;
            buf[r..r + 4].copy_from_slice(tag);
            buf[r + 8..r + 12].copy_from_slice(&(off as u32).to_be_bytes());
            buf[r + 12..r + 16].copy_from_slice(&(len as u32).to_be_bytes());
        }
        let advances = [1000u16, 500, 250];
        let (head_len, hhea_len) = (54usize, 36usize);
        let dir_len = 12 + 3 * 16;
        let head_off = dir_len;
        let hhea_off = head_off + head_len;
        let hmtx_off = hhea_off + hhea_len;
        let mut buf = vec![0u8; hmtx_off + advances.len() * 4];
        buf[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        buf[4..6].copy_from_slice(&3u16.to_be_bytes());
        put_rec(&mut buf, 0, b"head", head_off, head_len);
        put_rec(&mut buf, 1, b"hhea", hhea_off, hhea_len);
        put_rec(&mut buf, 2, b"hmtx", hmtx_off, advances.len() * 4);
        buf[head_off + 18..head_off + 20].copy_from_slice(&2048u16.to_be_bytes());
        buf[hhea_off + 34..hhea_off + 36].copy_from_slice(&(advances.len() as u16).to_be_bytes());
        for (i, &a) in advances.iter().enumerate() {
            buf[hmtx_off + i * 4..hmtx_off + i * 4 + 2].copy_from_slice(&a.to_be_bytes());
        }
        let m = parse_font_metrics(&buf).expect("metrics");
        assert!((m.advance_em(0).unwrap() - 1000.0 / 2048.0).abs() < 1e-6);
        assert!((m.advance_em(1).unwrap() - 500.0 / 2048.0).abs() < 1e-6);
        // A glyph id past numberOfHMetrics shares the last record's advance.
        assert!((m.advance_em(99).unwrap() - 250.0 / 2048.0).abs() < 1e-6);
    }

    #[test]
    fn parse_font_metrics_rejects_ttc_and_garbage() {
        assert!(parse_font_metrics(b"ttcf____________").is_none());
        assert!(parse_font_metrics(b"junk").is_none());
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
