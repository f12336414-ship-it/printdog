//! Extract a single FixedPage XML stream from an XPS OPC package.
//!
//! Companion to [`crate::xps::page_count`]: where `count_pages` only counts
//! `*.fpage` entries, this function actually reads the bytes of the
//! `n`-th page so [`crate::xps::glyphs::parse_fixed_page`] can run on it.
//!
//! Page ordering: real producers number pages numerically (1.fpage,
//! 2.fpage, …, 10.fpage, …). Lexicographic sort breaks at the 9 → 10
//! boundary, so we extract the integers in `Documents/<doc>/Pages/<page>.fpage`
//! and sort by `(doc, page)`. Entries that don't match the canonical
//! pattern are ignored (matching `page_count.rs`'s behavior).
//!
//! Piecewise OPC parts: Chrome (and at times other producers) split a
//! single FixedPage across multiple `<page>.fpage/[N].piece` entries. We
//! collapse those to one logical `(doc, page)` and let
//! [`crate::xps::opc::read_archive_entry`] reassemble the bytes.

use std::collections::BTreeMap;
use std::io::Cursor;

/// Pull the FixedPage XML for a given 0-based page index out of an XPS
/// package. Returns `None` if the index is out of range, the bytes aren't
/// a valid ZIP, or the entry isn't readable as UTF-8.
pub fn extract_fixed_page_xml(xps_bytes: &[u8], page_index: u32) -> Option<String> {
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;
    // Map (doc, page) → logical part path. BTreeMap gives the natural
    // numeric order over (doc, page); first-write-wins so multiple piece
    // entries that share a logical name only register once.
    let mut by_doc_page: BTreeMap<(u32, u32), String> = BTreeMap::new();
    for i in 0..archive.len() {
        let name = match archive.by_index(i) {
            Ok(e) => e.name().to_string(),
            Err(_) => continue,
        };
        let logical = crate::xps::opc::logical_part_name(&name);
        if let Some((doc, page)) = parse_page_path(logical) {
            by_doc_page
                .entry((doc, page))
                .or_insert_with(|| logical.to_string());
        }
    }
    let logical_path = by_doc_page.values().nth(page_index as usize)?.clone();
    let bytes = crate::xps::opc::read_archive_entry(&mut archive, &logical_path)?;
    String::from_utf8(bytes).ok()
}

/// Match `Documents/<doc>/Pages/<page>.fpage` (case-insensitive, lowercase
/// after trim) and return the integer pair if the path is canonical.
fn parse_page_path(path: &str) -> Option<(u32, u32)> {
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".fpage") {
        return None;
    }
    let stripped = lower.strip_suffix(".fpage")?;
    // Expect: documents/<doc>/pages/<page>
    let mut parts = stripped.split('/');
    if parts.next()? != "documents" {
        return None;
    }
    let doc: u32 = parts.next()?.parse().ok()?;
    if parts.next()? != "pages" {
        return None;
    }
    let page: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((doc, page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    /// Build a minimal XPS ZIP with `n` pages, embedding the page index
    /// inside the page XML so callers can verify the right page came out.
    fn synth_xps_with_pages(n: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            for i in 1..=n {
                zip.start_file(format!("Documents/1/Pages/{i}.fpage"), opts)
                    .unwrap();
                let xml = format!(
                    r#"<FixedPage Width="100" Height="200"><Glyphs UnicodeString="page{i}"/></FixedPage>"#
                );
                zip.write_all(xml.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        buf
    }

    #[test]
    fn extracts_first_and_last_page_in_order() {
        let xps = synth_xps_with_pages(3);
        let p0 = extract_fixed_page_xml(&xps, 0).expect("page 0");
        let p2 = extract_fixed_page_xml(&xps, 2).expect("page 2");
        assert!(p0.contains("page1"), "got: {p0}");
        assert!(p2.contains("page3"), "got: {p2}");
    }

    #[test]
    fn out_of_range_index_returns_none() {
        let xps = synth_xps_with_pages(2);
        assert!(extract_fixed_page_xml(&xps, 5).is_none());
    }

    #[test]
    fn parse_page_path_matches_canonical() {
        assert_eq!(parse_page_path("Documents/1/Pages/1.fpage"), Some((1, 1)));
        assert_eq!(parse_page_path("Documents/2/Pages/10.fpage"), Some((2, 10)));
        // case-insensitive
        assert_eq!(parse_page_path("DOCUMENTS/1/PAGES/1.FPAGE"), Some((1, 1)));
    }

    #[test]
    fn parse_page_path_rejects_decoys() {
        assert!(parse_page_path("Documents/1/decoy.fpage").is_none());
        assert!(parse_page_path("Documents/1/Pages/extra/1.fpage").is_none());
        assert!(parse_page_path("_rels/Documents/1/Pages/1.fpage.rels").is_none());
    }

    #[test]
    fn extracts_piecewise_fixed_page_xml() {
        // Chrome's print path stores `1.fpage` as two pieces. Verify we
        // reassemble the XML rather than reading just `[0].piece` bytes.
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[0].piece", opts)
                .unwrap();
            zip.write_all(br#"<FixedPage Width="100" Height="200">"#)
                .unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[1].last.piece", opts)
                .unwrap();
            zip.write_all(br#"<Glyphs UnicodeString="page1"/></FixedPage>"#)
                .unwrap();
            zip.finish().unwrap();
        }
        let got = extract_fixed_page_xml(&buf, 0).expect("page 0");
        assert!(got.starts_with("<FixedPage"), "head missing: {got}");
        assert!(got.contains("page1"), "body missing: {got}");
        assert!(got.ends_with("</FixedPage>"), "tail missing: {got}");
    }

    #[test]
    fn piecewise_pages_index_in_doc_page_order() {
        // Two piecewise pages in scrambled CD order. Index 0 must still be
        // page 1, index 1 must be page 2.
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Pages/2.fpage/[1].last.piece", opts)
                .unwrap();
            zip.write_all(br#"page2-tail</FixedPage>"#).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[1].last.piece", opts)
                .unwrap();
            zip.write_all(br#"page1-tail</FixedPage>"#).unwrap();
            zip.start_file("Documents/1/Pages/2.fpage/[0].piece", opts)
                .unwrap();
            zip.write_all(br#"<FixedPage>"#).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[0].piece", opts)
                .unwrap();
            zip.write_all(br#"<FixedPage>"#).unwrap();
            zip.finish().unwrap();
        }
        let p0 = extract_fixed_page_xml(&buf, 0).expect("page 0");
        let p1 = extract_fixed_page_xml(&buf, 1).expect("page 1");
        assert!(p0.contains("page1-tail"), "got: {p0}");
        assert!(p1.contains("page2-tail"), "got: {p1}");
    }

    #[test]
    fn handles_double_digit_page_ordering() {
        // 10 pages — lexicographic would put "10" before "2".
        let xps = synth_xps_with_pages(10);
        let p9 = extract_fixed_page_xml(&xps, 9).expect("page 9");
        assert!(p9.contains("page10"), "expected page10, got: {p9}");
        let p1 = extract_fixed_page_xml(&xps, 1).expect("page 1");
        assert!(p1.contains("page2"), "expected page2, got: {p1}");
    }
}
