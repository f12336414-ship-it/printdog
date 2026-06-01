//! Tiny OPC (Open Packaging Conventions) helpers shared by `fonts` and
//! `images`. XPS is an OPC ZIP container; both font and image lookups need
//! the same case-insensitive entry-name fallback (OPC part names are
//! case-insensitive but `ZipArchive::by_name` is case-sensitive).
//!
//! Piecewise (interleaved) parts: per ECMA-376 / ISO/IEC 29500-2, an OPC
//! producer is allowed to split a single logical part across multiple ZIP
//! entries named `<part>/[0].piece`, `<part>/[1].piece`, …,
//! `<part>/[N].last.piece`. Real-world XPS from Chrome / WPS / Notepad
//! stores fonts, images, and even FixedPage XML this way. `read_pieces`
//! reassembles them transparently so callers above this layer never need
//! to know whether a part is a single ZIP entry or many.

use std::collections::BTreeSet;
use std::io::{Cursor, Read, Write};

/// Strip braces, percent-encode (`%XX`) decode, and lowercase a path
/// fragment so two slightly different spellings of the same OPC part
/// compare equal. Used by the matcher's last-chance pass.
pub(crate) fn loose_eq_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push((h * 16 + l) as u8 as char);
                i += 3;
                continue;
            }
        }
        if b == b'{' || b == b'}' {
            i += 1;
            continue;
        }
        out.push(b.to_ascii_lowercase() as char);
        i += 1;
    }
    out
}

/// Look up an entry by case-insensitive path and read it fully. The two
/// passes are needed because `ZipArchive::by_name` and `by_index` each take
/// `&mut self`, so a literal-then-fallback pattern that holds the literal
/// result alive while scanning by index doesn't borrow-check.
pub(crate) fn read_archive_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    entry_path: &str,
) -> Option<Vec<u8>> {
    let entry_path = entry_path.trim_start_matches('/');

    fn normalize_suffix(path: &str) -> String {
        let trimmed = path.trim().trim_start_matches('/');
        let without_parents = trimmed.trim_start_matches("../");
        without_parents.to_ascii_lowercase()
    }

    // First try the literal name; if found, capture its index so we can
    // re-open it without holding the prior borrow.
    let mut idx = None;
    {
        let target = entry_path.to_string();
        for i in 0..archive.len() {
            let matches = archive
                .by_index(i)
                .ok()
                .map(|e| e.name() == target)
                .unwrap_or(false);
            if matches {
                idx = Some(i);
                break;
            }
        }
    }
    if idx.is_none() {
        let target = entry_path.to_ascii_lowercase();
        for i in 0..archive.len() {
            let matches = archive
                .by_index(i)
                .ok()
                .map(|e| e.name().to_ascii_lowercase() == target)
                .unwrap_or(false);
            if matches {
                idx = Some(i);
                break;
            }
        }
    }
    if idx.is_none() && entry_path.contains("../") {
        let target = normalize_suffix(entry_path);
        for i in 0..archive.len() {
            let matches = archive
                .by_index(i)
                .ok()
                .map(|e| e.name().to_ascii_lowercase().ends_with(&target))
                .unwrap_or(false);
            if matches {
                idx = Some(i);
                break;
            }
        }
    }
    // Last-chance: compare with `loose_eq_key` so braced/un-braced GUIDs and
    // percent-encoded spellings compare equal. Only triggered when all the
    // strict passes above missed.
    if idx.is_none() {
        let target_loose = loose_eq_key(entry_path);
        let target_suffix = if entry_path.contains("../") {
            loose_eq_key(entry_path.trim_start_matches("../"))
        } else {
            target_loose.clone()
        };
        for i in 0..archive.len() {
            let matches = archive
                .by_index(i)
                .ok()
                .map(|e| {
                    let k = loose_eq_key(e.name());
                    k == target_loose || k.ends_with(&target_suffix)
                })
                .unwrap_or(false);
            if matches {
                idx = Some(i);
                break;
            }
        }
    }
    if let Some(idx) = idx {
        let mut entry = archive.by_index(idx).ok()?;
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf).ok()?;
        return Some(buf);
    }
    // Final fallback: the part may be stored as interleaved pieces. Reassemble
    // them in order and return the concatenated bytes.
    read_pieces(archive, entry_path)
}

/// Parse a final path segment of the form `[N].piece` or `[N].last.piece`
/// into `(index, is_last)`. Returns `None` for any other shape so callers
/// can leave the segment alone.
fn parse_piece_segment(seg: &str) -> Option<(u32, bool)> {
    if !seg.starts_with('[') {
        return None;
    }
    let close = seg.find(']')?;
    let idx: u32 = seg[1..close].parse().ok()?;
    let suffix_lower = seg[close + 1..].to_ascii_lowercase();
    if suffix_lower == ".piece" {
        Some((idx, false))
    } else if suffix_lower == ".last.piece" {
        Some((idx, true))
    } else {
        None
    }
}

/// If `entry_name` ends with a `/[N].piece` or `/[N].last.piece` segment,
/// return the path with that suffix stripped — i.e., the *logical* OPC
/// part name. Otherwise return `entry_name` unchanged. Callers that want
/// to count or iterate logical parts use this to dedupe pieces.
pub(crate) fn logical_part_name(entry_name: &str) -> &str {
    let slash = match entry_name.rfind('/') {
        Some(s) => s,
        None => return entry_name,
    };
    if parse_piece_segment(&entry_name[slash + 1..]).is_some() {
        &entry_name[..slash]
    } else {
        entry_name
    }
}

/// Return true when the OPC package contains at least one interleaved piece
/// entry. Used by external-tool adapters to distinguish "plain package" from
/// "package needed normalization but failed validation".
pub(crate) fn has_piecewise_parts(xps_bytes: &[u8]) -> bool {
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(xps_bytes)) else {
        return false;
    };
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        if logical_part_name(entry.name()) != entry.name() {
            return true;
        }
    }
    false
}

/// Rewrite an XPS package so every OPC piecewise part is materialized as a
/// normal single ZIP entry. Returns `None` when the package has no pieces, is
/// not a readable ZIP, contains a malformed piece run, or the normalized
/// package fails basic self-validation against the source package.
///
/// This is mainly for external tools that do not implement OPC interleaved
/// part reassembly themselves. Internal readers should prefer
/// [`read_archive_entry`] so they can avoid rewriting the whole package.
pub fn normalize_piecewise_package(xps_bytes: &[u8]) -> Option<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(xps_bytes)).ok()?;
    let mut piece_logical_names = BTreeSet::new();
    let mut literal_names_lower = BTreeSet::new();
    let mut passthrough_indices = Vec::new();

    for i in 0..archive.len() {
        let entry = archive.by_index(i).ok()?;
        let name = entry.name().to_string();
        let logical = logical_part_name(&name);
        if logical == name {
            literal_names_lower.insert(name.to_ascii_lowercase());
            passthrough_indices.push((i, name, entry.is_dir()));
        } else {
            piece_logical_names.insert(logical.to_string());
        }
    }

    if piece_logical_names.is_empty() {
        return None;
    }

    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        for (idx, name, is_dir) in passthrough_indices {
            if is_dir {
                writer.add_directory(name, opts).ok()?;
                continue;
            }
            let mut entry = archive.by_index(idx).ok()?;
            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut bytes).ok()?;
            writer.start_file(name, opts).ok()?;
            writer.write_all(&bytes).ok()?;
        }

        for logical_name in &piece_logical_names {
            if literal_names_lower.contains(&logical_name.to_ascii_lowercase()) {
                continue;
            }
            let bytes = read_archive_entry(&mut archive, logical_name)?;
            writer.start_file(logical_name.as_str(), opts).ok()?;
            writer.write_all(&bytes).ok()?;
        }

        writer.finish().ok()?;
    }

    if !validate_normalized_piecewise_package(xps_bytes, &out, &piece_logical_names) {
        return None;
    }
    Some(out)
}

fn validate_normalized_piecewise_package(
    source: &[u8],
    normalized: &[u8],
    piece_logical_names: &BTreeSet<String>,
) -> bool {
    if let (Some(source_pages), Some(normalized_pages)) = (
        crate::xps::page_count::count_pages(source),
        crate::xps::page_count::count_pages(normalized),
    ) {
        if source_pages != normalized_pages {
            return false;
        }
    }

    let mut normalized_archive = match zip::ZipArchive::new(Cursor::new(normalized)) {
        Ok(archive) => archive,
        Err(_) => return false,
    };
    for i in 0..normalized_archive.len() {
        let Ok(entry) = normalized_archive.by_index(i) else {
            return false;
        };
        if logical_part_name(entry.name()) != entry.name() {
            return false;
        }
    }

    let mut source_archive = match zip::ZipArchive::new(Cursor::new(source)) {
        Ok(archive) => archive,
        Err(_) => return false,
    };
    for logical_name in piece_logical_names {
        let Some(source_bytes) = read_archive_entry(&mut source_archive, logical_name) else {
            return false;
        };
        let Some(normalized_bytes) = read_archive_entry(&mut normalized_archive, logical_name)
        else {
            return false;
        };
        if source_bytes != normalized_bytes {
            return false;
        }
        if is_xmlish_part_name(logical_name) && !is_well_formed_utf8_xml(&normalized_bytes) {
            return false;
        }
    }

    true
}

fn is_xmlish_part_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xml")
        || lower.ends_with(".rels")
        || lower.ends_with(".fdseq")
        || lower.ends_with(".fdoc")
        || lower.ends_with(".fpage")
}

fn is_well_formed_utf8_xml(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        // XPS XML is normally UTF-8, but XML can legally be encoded
        // differently. Avoid rejecting a package only because this cheap
        // validator cannot decode its declaration.
        return true;
    };
    let mut reader = quick_xml::Reader::from_str(text);
    reader.config_mut().trim_text(false);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// True if `part` matches `entry_path` under the same loose comparison
/// `read_archive_entry` uses (case-insensitive, brace/percent tolerant,
/// and accepting `../`-relative URIs as suffix matches).
fn part_path_matches(part: &str, entry_path: &str) -> bool {
    let part_loose = loose_eq_key(part);
    let target_loose = loose_eq_key(entry_path);
    if part_loose == target_loose {
        return true;
    }
    let suffix = loose_eq_key(entry_path.trim_start_matches("../"));
    !suffix.is_empty() && part_loose.ends_with(&suffix)
}

/// Find every `<part>/[N].(last.)?piece` entry whose `<part>` matches
/// `entry_path`, validate the run is contiguous from 0..K with the
/// `.last.piece` marker on the highest index, and return the
/// concatenated bytes. Returns `None` if no pieces match or the run is
/// malformed (gap, duplicate, or missing `last`).
fn read_pieces(archive: &mut zip::ZipArchive<Cursor<&[u8]>>, entry_path: &str) -> Option<Vec<u8>> {
    let mut pieces: Vec<(u32, bool, usize)> = Vec::new();
    for i in 0..archive.len() {
        let name = match archive.by_index(i) {
            Ok(e) => e.name().to_string(),
            Err(_) => continue,
        };
        let slash = match name.rfind('/') {
            Some(s) => s,
            None => continue,
        };
        let (idx, is_last) = match parse_piece_segment(&name[slash + 1..]) {
            Some(t) => t,
            None => continue,
        };
        if !part_path_matches(&name[..slash], entry_path) {
            continue;
        }
        pieces.push((idx, is_last, i));
    }
    if pieces.is_empty() {
        return None;
    }
    pieces.sort_by_key(|(idx, _, _)| *idx);
    // Validate: indices form 0..K and the only `.last.piece` is the highest.
    for (i, (idx, is_last, _)) in pieces.iter().enumerate() {
        if *idx as usize != i {
            return None;
        }
        let want_last = i + 1 == pieces.len();
        if *is_last != want_last {
            return None;
        }
    }
    let mut out: Vec<u8> = Vec::new();
    for (_, _, archive_idx) in &pieces {
        let mut entry = archive.by_index(*archive_idx).ok()?;
        out.reserve(entry.size() as usize);
        entry.read_to_end(&mut out).ok()?;
    }
    Some(out)
}

/// List archive entry names whose **case-insensitive** path contains
/// `prefix`. Used for diagnostic logging when a font / image URI fails to
/// resolve so the operator can see what the package actually contains.
/// Bounded to `limit` results to keep log size sane.
pub(crate) fn list_entries_containing(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    prefix: &str,
    limit: usize,
) -> Vec<String> {
    let needle = prefix.to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        if out.len() >= limit {
            break;
        }
        if let Ok(e) = archive.by_index(i) {
            if e.name().to_ascii_lowercase().contains(&needle) {
                out.push(e.name().to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn build_xps(entry_path: &str, bytes: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file(entry_path, opts).unwrap();
            zip.write_all(bytes).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn reads_exact_case_insensitive_entry() {
        let payload = b"font-bytes";
        let xps = build_xps("RESOURCES/FONTS/SEGOE.TTF", payload);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "/resources/fonts/segoe.ttf").unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn reads_relative_parent_entry_by_suffix() {
        let payload = b"font-bytes";
        let xps = build_xps("Documents/1/Resources/Fonts/abc.odttf", payload);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "../Resources/Fonts/abc.odttf").unwrap();
        assert_eq!(got, payload);
    }

    /// Real WPS / Notepad XPS sometimes drops the `{}` around a font/image
    /// GUID in the URI but keeps them in the part name (or vice-versa). The
    /// loose-key fallback should still match.
    #[test]
    fn matches_braced_part_against_unbraced_uri() {
        let payload = b"font-bytes";
        let xps = build_xps(
            "Documents/1/Resources/Fonts/{ABCDEF12-3456-7890-ABCD-EF1234567890}.odttf",
            payload,
        );
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(
            &mut archive,
            "../Resources/Fonts/ABCDEF12-3456-7890-ABCD-EF1234567890.odttf",
        )
        .unwrap();
        assert_eq!(got, payload);
    }

    #[test]
    fn matches_percent_encoded_uri_against_literal_part() {
        let payload = b"image-bytes";
        let xps = build_xps("Documents/1/Resources/Images/My Pic.JPG", payload);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "../Resources/Images/My%20Pic.JPG").unwrap();
        assert_eq!(got, payload);
    }

    /// Build a ZIP whose entries are arbitrary `(path, bytes)` pairs. Used
    /// by piecewise-OPC tests to drop in `[0].piece` / `[1].last.piece`
    /// entries without going through `start_file` per piece in each test.
    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (path, data) in entries {
                zip.start_file(*path, opts).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn parse_piece_segment_recognizes_both_shapes() {
        assert_eq!(parse_piece_segment("[0].piece"), Some((0, false)));
        assert_eq!(parse_piece_segment("[3].last.piece"), Some((3, true)));
        assert_eq!(parse_piece_segment("[12].PIECE"), Some((12, false)));
        assert_eq!(parse_piece_segment("[0].LAST.PIECE"), Some((0, true)));
        assert!(parse_piece_segment("1.fpage").is_none());
        assert!(parse_piece_segment("[abc].piece").is_none());
        assert!(parse_piece_segment("[0]").is_none());
    }

    #[test]
    fn logical_part_name_strips_piece_suffix() {
        assert_eq!(
            logical_part_name("Documents/1/Resources/Fonts/abc.odttf/[0].piece"),
            "Documents/1/Resources/Fonts/abc.odttf"
        );
        assert_eq!(
            logical_part_name("Documents/1/Pages/1.fpage/[1].last.piece"),
            "Documents/1/Pages/1.fpage"
        );
        assert_eq!(
            logical_part_name("Documents/1/Pages/1.fpage"),
            "Documents/1/Pages/1.fpage"
        );
    }

    #[test]
    fn reads_piecewise_part_in_index_order() {
        // Pieces stored out of order in the central directory must still
        // come back concatenated by index, last piece included.
        let xps = build_zip(&[
            ("[Content_Types].xml", b""),
            (
                "Documents/1/Resources/Images/1.JPG/[1].last.piece",
                b"-tail",
            ),
            ("Documents/1/Resources/Images/1.JPG/[0].piece", b"head"),
        ]);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "../Resources/Images/1.JPG").unwrap();
        assert_eq!(got, b"head-tail");
    }

    #[test]
    fn reads_piecewise_part_with_three_chunks() {
        let xps = build_zip(&[
            ("[Content_Types].xml", b""),
            ("Documents/1/Pages/1.fpage/[0].piece", b"<Fixed"),
            ("Documents/1/Pages/1.fpage/[1].piece", b"Page>"),
            ("Documents/1/Pages/1.fpage/[2].last.piece", b"</FixedPage>"),
        ]);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "Documents/1/Pages/1.fpage").unwrap();
        assert_eq!(got, b"<FixedPage></FixedPage>");
    }

    #[test]
    fn normalize_piecewise_package_returns_none_for_plain_package() {
        let xps = build_zip(&[
            ("[Content_Types].xml", b"types"),
            ("Documents/1/Pages/1.fpage", b"<FixedPage/>"),
        ]);

        assert!(normalize_piecewise_package(&xps).is_none());
    }

    #[test]
    fn normalize_piecewise_package_materializes_logical_parts() {
        let xps = build_zip(&[
            ("_rels/.rels", b"rels"),
            ("[Content_Types].xml/[0].last.piece", b"<Types/>"),
            (
                "Documents/1/Pages/1.fpage/[1].last.piece",
                b"tail</FixedPage>",
            ),
            ("Documents/1/Pages/1.fpage/[0].piece", b"<FixedPage>head-"),
        ]);

        let normalized = normalize_piecewise_package(&xps).expect("normalized package");
        let mut archive = zip::ZipArchive::new(Cursor::new(normalized.as_slice())).unwrap();
        assert!(archive.by_name("_rels/.rels").is_ok());
        assert!(archive.by_name("[Content_Types].xml").is_ok());
        assert!(archive.by_name("Documents/1/Pages/1.fpage").is_ok());
        assert!(
            archive
                .by_name("[Content_Types].xml/[0].last.piece")
                .is_err()
        );
        assert!(
            archive
                .by_name("Documents/1/Pages/1.fpage/[0].piece")
                .is_err()
        );

        let got = read_archive_entry(&mut archive, "Documents/1/Pages/1.fpage").unwrap();
        assert_eq!(got, b"<FixedPage>head-tail</FixedPage>");
    }

    #[test]
    fn normalize_piecewise_package_keeps_literal_entry_when_pieces_coexist() {
        let xps = build_zip(&[
            ("[Content_Types].xml", b"types"),
            ("Documents/1/Pages/1.fpage", b"<FixedPage/>"),
            ("Documents/1/Pages/1.fpage/[0].piece", b"piece-"),
            ("Documents/1/Pages/1.fpage/[1].last.piece", b"bytes"),
        ]);

        let normalized = normalize_piecewise_package(&xps).expect("normalized package");
        let mut archive = zip::ZipArchive::new(Cursor::new(normalized.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "Documents/1/Pages/1.fpage").unwrap();
        assert_eq!(got, b"<FixedPage/>");
        assert_eq!(archive.len(), 2);
    }

    #[test]
    fn has_piecewise_parts_detects_interleaved_entries() {
        let plain = build_zip(&[("Documents/1/Pages/1.fpage", b"<FixedPage/>")]);
        assert!(!has_piecewise_parts(&plain));

        let piecewise = build_zip(&[("Documents/1/Pages/1.fpage/[0].last.piece", b"<FixedPage/>")]);
        assert!(has_piecewise_parts(&piecewise));
    }

    #[test]
    fn normalize_piecewise_package_rejects_invalid_merged_xml() {
        let xps = build_zip(&[
            ("[Content_Types].xml", b"<Types/>"),
            ("Documents/1/Pages/1.fpage/[0].piece", b"<FixedPage>"),
            ("Documents/1/Pages/1.fpage/[1].last.piece", b"</WrongRoot>"),
        ]);

        assert!(has_piecewise_parts(&xps));
        assert!(normalize_piecewise_package(&xps).is_none());
    }

    #[test]
    fn piecewise_lookup_handles_relative_uri() {
        // A `../Resources/Fonts/...` URI should still find pieces even when
        // the package stores them under `Documents/1/Resources/Fonts/...`.
        let xps = build_zip(&[
            ("[Content_Types].xml", b""),
            ("Documents/1/Resources/Fonts/abc.odttf/[0].piece", b"font-"),
            (
                "Documents/1/Resources/Fonts/abc.odttf/[1].last.piece",
                b"bytes",
            ),
        ]);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "../Resources/Fonts/abc.odttf").unwrap();
        assert_eq!(got, b"font-bytes");
    }

    #[test]
    fn malformed_piece_run_returns_none() {
        // Missing `last.piece` marker: must not silently return a partial
        // reassembly.
        let xps = build_zip(&[
            ("[Content_Types].xml", b""),
            ("Documents/1/Pages/1.fpage/[0].piece", b"a"),
            ("Documents/1/Pages/1.fpage/[1].piece", b"b"),
        ]);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        assert!(read_archive_entry(&mut archive, "Documents/1/Pages/1.fpage").is_none());
    }

    #[test]
    fn piecewise_lookup_skipped_when_literal_entry_exists() {
        // If a literal single-file entry exists, the literal-match passes
        // win and we never enter `read_pieces`. Sanity check that we don't
        // blow up if pieces happen to coexist with the same logical name.
        let xps = build_zip(&[
            ("[Content_Types].xml", b""),
            ("Documents/1/Pages/1.fpage", b"WHOLE"),
            ("Documents/1/Pages/1.fpage/[0].piece", b"PIECE0"),
            ("Documents/1/Pages/1.fpage/[1].last.piece", b"PIECE1"),
        ]);
        let mut archive = zip::ZipArchive::new(Cursor::new(xps.as_slice())).unwrap();
        let got = read_archive_entry(&mut archive, "Documents/1/Pages/1.fpage").unwrap();
        assert_eq!(got, b"WHOLE");
    }

    #[test]
    fn list_entries_containing_finds_resources() {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for path in [
                "[Content_Types].xml",
                "Documents/1/Resources/Fonts/a.odttf",
                "Documents/1/Resources/Fonts/b.odttf",
                "Documents/1/Resources/Images/0.jpg",
            ] {
                zip.start_file(path, opts).unwrap();
                zip.write_all(b"x").unwrap();
            }
            zip.finish().unwrap();
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(buf.as_slice())).unwrap();
        let fonts = list_entries_containing(&mut archive, "Resources/Fonts/", 10);
        assert_eq!(fonts.len(), 2);
        let images = list_entries_containing(&mut archive, "resources/images/", 10);
        assert_eq!(images.len(), 1);
    }
}
