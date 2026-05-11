//! XPS page-count probe.
//!
//! XPS is an OPC ZIP container. Each FixedPage lives at
//! `Documents/<n>/Pages/<m>.fpage`. We count pages by scanning the central
//! directory for `.fpage` entries — no decompression, no XML parsing.
//!
//! Piecewise OPC parts: a producer may store one logical FixedPage as
//! multiple `<page>.fpage/[N].piece` entries. We dedupe those by their
//! logical part name (see [`crate::xps::opc::logical_part_name`]) so a
//! split page still counts as a single page.
//!
//! Returns `None` if the byte slice is not a recognizable ZIP, the central
//! directory is corrupt, or no `.fpage` entries are found. Callers fall
//! back to a default of 1 page in that case (P2-2 behavior was always 1
//! page; this is a safe degradation).

use std::collections::HashSet;
use std::io::Cursor;

/// Count `.fpage` entries in an XPS OPC package. Returns `None` for any
/// parse failure so the caller can fall back to a default.
pub fn count_pages(xps_bytes: &[u8]) -> Option<u32> {
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;
    let len = archive.len();
    let mut seen: HashSet<String> = HashSet::new();
    for i in 0..len {
        let entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(_) => continue,
        };
        // Strip a `/[N].piece` suffix, if any, so two pieces of the same
        // logical FixedPage don't double-count.
        let logical = crate::xps::opc::logical_part_name(entry.name());
        if is_fixed_page_path(logical) {
            seen.insert(logical.to_ascii_lowercase());
        }
    }
    if seen.is_empty() {
        None
    } else {
        Some(seen.len() as u32)
    }
}

fn is_fixed_page_path(path: &str) -> bool {
    if !path.to_ascii_lowercase().ends_with(".fpage") {
        return false;
    }
    // Reject decoy entries that happen to end in .fpage but aren't under a
    // Documents/<n>/Pages/ tree (e.g., a relationship file someone named
    // _rels/foo.fpage). Real producers (Microsoft, Foxit, Chrome) all keep
    // the canonical path.
    let lower = path.to_ascii_lowercase();
    lower.contains("/pages/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    /// Synthesize a tiny "XPS package" with N FixedPage entries plus some
    /// noise files so the test exercises the actual ZIP central-directory
    /// scan rather than a string match.
    fn synth_xps_with_pages(n: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            // Realistic noise the page counter must ignore.
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.start_file("Documents/1/FixedDocument.fdoc", opts)
                .unwrap();
            // Decoy: not under /Pages/, must NOT count.
            zip.start_file("Documents/1/decoy.fpage", opts).unwrap();
            for i in 1..=n {
                zip.start_file(format!("Documents/1/Pages/{i}.fpage"), opts)
                    .unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn counts_single_page_xps() {
        let xps = synth_xps_with_pages(1);
        assert_eq!(count_pages(&xps), Some(1));
    }

    #[test]
    fn counts_three_page_xps() {
        let xps = synth_xps_with_pages(3);
        assert_eq!(count_pages(&xps), Some(3));
    }

    #[test]
    fn corrupt_zip_returns_none() {
        // Random bytes that aren't a ZIP at all.
        let garbage = b"definitely not an OPC package".to_vec();
        assert_eq!(count_pages(&garbage), None);
    }

    #[test]
    fn empty_zip_returns_none() {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            zip.start_file(
                "[Content_Types].xml",
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(count_pages(&buf), None);
    }

    #[test]
    fn counts_piecewise_pages_as_single_logical_pages() {
        // Two logical pages, each split into 2 pieces. Should report 2,
        // not 4.
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            for page in 1..=2 {
                zip.start_file(format!("Documents/1/Pages/{page}.fpage/[0].piece"), opts)
                    .unwrap();
                zip.start_file(
                    format!("Documents/1/Pages/{page}.fpage/[1].last.piece"),
                    opts,
                )
                .unwrap();
            }
            zip.finish().unwrap();
        }
        assert_eq!(count_pages(&buf), Some(2));
    }

    #[test]
    fn counts_mixed_pieced_and_whole_pages() {
        // Page 1 is piecewise, page 2 is a single entry. Both should count.
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[0].piece", opts)
                .unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[1].last.piece", opts)
                .unwrap();
            zip.start_file("Documents/1/Pages/2.fpage", opts).unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(count_pages(&buf), Some(2));
    }

    #[test]
    fn decoy_fpage_outside_pages_dir_does_not_count() {
        // Only a decoy at Documents/1/decoy.fpage; no Pages/ entry.
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("Documents/1/decoy.fpage", opts).unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(count_pages(&buf), None);
    }
}
