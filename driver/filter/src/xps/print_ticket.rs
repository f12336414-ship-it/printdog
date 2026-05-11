//! Extract the job-level PrintTicket XML from an XPS OPC package.
//!
//! XPS / OPC layers PrintTicket into three scopes (job / document / page),
//! one relationship file per scope. The spooler's merged user selection
//! lands at job scope, attached to the FixedDocumentSequence:
//!
//! ```text
//! _rels/.rels                                ── points at FixedDocSeq
//! FixedDocumentSequence.fdseq                ── the FDS itself
//! _rels/FixedDocumentSequence.fdseq.rels    ── points at MetaData/Job_PT.xml
//! MetaData/Job_PT.xml                        ── PrintTicket XML
//! ```
//!
//! We follow that chain and hand the XML back to the caller, which feeds it
//! into [`crate::ticket::parse_minimal`]. Any rels file shape we don't
//! understand (no FDS, no PT relationship, malformed XML) returns `None` so
//! the caller can fall back to whatever ticket the spooler / unit test
//! supplied directly.
//!
//! This module is read-only. It is a pure function over the buffered XPS
//! bytes, which means unit tests can synthesize XPS packages on the fly
//! without touching the COM pipeline.

use std::io::Cursor;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

use crate::xps::opc::read_archive_entry;

/// Pull the job-level PrintTicket XML out of an XPS OPC package, or
/// `None` if the package doesn't carry one (or the rels chain is
/// unreadable).
pub fn extract_print_ticket_xml(xps_bytes: &[u8]) -> Option<String> {
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;

    // Step 1: package-level rels names the FixedDocumentSequence.
    let pkg_rels = read_archive_entry(&mut archive, "_rels/.rels")?;
    let fdseq_part = find_relationship_target(&pkg_rels, "fixedrepresentation")?;

    // Step 2: FDS-level rels (sibling _rels/<fdseq>.rels) names the PT part.
    let fdseq_rels_path = sibling_rels_path(&fdseq_part);
    let fdseq_rels = read_archive_entry(&mut archive, &fdseq_rels_path)?;
    let pt_target = find_relationship_target(&fdseq_rels, "printticket")?;

    // Step 3: resolve the target against the FDS and read its bytes.
    let pt_part = resolve_relationship_target(&fdseq_part, &pt_target);
    let bytes = read_archive_entry(&mut archive, &pt_part)?;
    decode_xml_bytes(&bytes)
}

/// Parse an OPC rels file and return the first `Target` whose `Type`
/// case-insensitively ends with `type_suffix`. Suffix matching is more
/// robust than exact match because the PrintTicket relationship URL is
/// well-known but we don't want to break if a future version of XPS
/// changes its scheme prefix.
fn find_relationship_target(rels_xml: &[u8], type_suffix: &str) -> Option<String> {
    let mut reader = Reader::from_reader(rels_xml);
    reader.config_mut().trim_text(true);
    let suffix_lower = type_suffix.to_ascii_lowercase();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = local_name(&e.name().0);
                if name.eq_ignore_ascii_case("relationship") {
                    let r#type = attr_value(&e, b"Type").unwrap_or_default();
                    if r#type.to_ascii_lowercase().ends_with(&suffix_lower) {
                        if let Some(target) = attr_value(&e, b"Target") {
                            return Some(target);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// Compute the OPC rels-file path that holds relationships for `part_path`.
/// `Documents/1/FixedDoc.fdoc` → `Documents/1/_rels/FixedDoc.fdoc.rels`,
/// `FixedDocumentSequence.fdseq` → `_rels/FixedDocumentSequence.fdseq.rels`.
fn sibling_rels_path(part_path: &str) -> String {
    let normalized = part_path.trim_start_matches('/');
    let last_slash = normalized.rfind('/').map(|i| i + 1).unwrap_or(0);
    let dir = &normalized[..last_slash];
    let file = &normalized[last_slash..];
    format!("{dir}_rels/{file}.rels")
}

/// OPC §10.4.3.4 / RFC 3986 reference resolution. `target` is either an
/// absolute path (leading `/`, package-relative) or relative to the
/// folder of `source_part`.
fn resolve_relationship_target(source_part: &str, target: &str) -> String {
    if let Some(abs) = target.strip_prefix('/') {
        return abs.to_string();
    }
    let normalized = source_part.trim_start_matches('/');
    let dir_end = normalized.rfind('/').map(|i| i + 1).unwrap_or(0);
    format!("{}{}", &normalized[..dir_end], target)
}

/// Drop a UTF-8 BOM if present and convert to `String`. PrintTicket XML
/// produced by the Windows print spooler is UTF-8 in practice; UTF-16 can
/// be handled later if observed in the wild.
fn decode_xml_bytes(bytes: &[u8]) -> Option<String> {
    let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8(payload.to_vec()).ok()
}

/// Strip an XML namespace prefix (`r:Relationship` → `Relationship`).
fn local_name(qname: &[u8]) -> String {
    let s = std::str::from_utf8(qname).unwrap_or_default();
    s.rsplit_once(':')
        .map(|(_, name)| name)
        .unwrap_or(s)
        .to_string()
}

fn attr_value(elem: &BytesStart, key: &[u8]) -> Option<String> {
    elem.attributes().with_checks(false).find_map(|a| match a {
        Ok(attr) if attr.key.0.eq_ignore_ascii_case(key) => {
            Some(String::from_utf8_lossy(&attr.value).to_string())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    /// Synthesize a minimal XPS-shaped ZIP with the canonical rels chain
    /// pointing at a PrintTicket part. `pt_target` is the literal
    /// `Target` attribute we want to test (absolute vs relative).
    fn build_xps_with_print_ticket(pt_target: &str, pt_xml: &[u8]) -> Vec<u8> {
        const PKG_RELS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="r1"
    Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation"
    Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#;

        let fds_rels = format!(
            r#"<?xml version="1.0" encoding="utf-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="r2"
    Type="http://schemas.microsoft.com/xps/2005/06/printticket"
    Target="{pt_target}"/>
</Relationships>"#
        );

        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(PKG_RELS.as_bytes()).unwrap();
            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.write_all(b"<FixedDocumentSequence/>").unwrap();
            zip.start_file("_rels/FixedDocumentSequence.fdseq.rels", opts)
                .unwrap();
            zip.write_all(fds_rels.as_bytes()).unwrap();
            // Resolve the Target ourselves to know where to drop the PT
            // bytes; mirrors what the consumer code does.
            let pt_part = resolve_relationship_target("FixedDocumentSequence.fdseq", pt_target);
            zip.start_file(pt_part, opts).unwrap();
            zip.write_all(pt_xml).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    const PT_SAMPLE: &[u8] = br#"<psf:PrintTicket xmlns:psf="x" xmlns:psk="y">
  <psf:Feature name="psk:PageOrientation"><psf:Option name="psk:Landscape"/></psf:Feature>
</psf:PrintTicket>"#;

    #[test]
    fn extracts_with_absolute_target() {
        let xps = build_xps_with_print_ticket("/MetaData/Job_PT.xml", PT_SAMPLE);
        let xml = extract_print_ticket_xml(&xps).expect("PT extracted");
        assert!(xml.contains("psk:Landscape"), "got: {xml}");
    }

    #[test]
    fn extracts_with_relative_target() {
        let xps = build_xps_with_print_ticket("MetaData/Job_PT.xml", PT_SAMPLE);
        let xml = extract_print_ticket_xml(&xps).expect("PT extracted");
        assert!(xml.contains("psk:Landscape"), "got: {xml}");
    }

    #[test]
    fn strips_utf8_bom_from_print_ticket() {
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice(PT_SAMPLE);
        let xps = build_xps_with_print_ticket("/MetaData/Job_PT.xml", &with_bom);
        let xml = extract_print_ticket_xml(&xps).expect("PT extracted");
        assert!(xml.starts_with("<psf:PrintTicket"), "got: {xml}");
    }

    #[test]
    fn returns_none_when_root_rels_missing() {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.finish().unwrap();
        }
        assert!(extract_print_ticket_xml(&buf).is_none());
    }

    #[test]
    fn returns_none_when_fds_rels_has_no_print_ticket() {
        const PKG_RELS: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation"
    Target="/FixedDocumentSequence.fdseq" Id="r1"/>
</Relationships>"#;
        const FDS_RELS: &str = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Type="http://schemas.microsoft.com/xps/2005/06/discardcontrol"
    Target="/DiscardControl.xml" Id="r2"/>
</Relationships>"#;
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(PKG_RELS.as_bytes()).unwrap();
            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.start_file("_rels/FixedDocumentSequence.fdseq.rels", opts)
                .unwrap();
            zip.write_all(FDS_RELS.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        assert!(extract_print_ticket_xml(&buf).is_none());
    }

    #[test]
    fn sibling_rels_path_for_root_part() {
        assert_eq!(
            sibling_rels_path("FixedDocumentSequence.fdseq"),
            "_rels/FixedDocumentSequence.fdseq.rels"
        );
    }

    #[test]
    fn sibling_rels_path_for_nested_part() {
        assert_eq!(
            sibling_rels_path("Documents/1/FixedDoc.fdoc"),
            "Documents/1/_rels/FixedDoc.fdoc.rels"
        );
    }

    #[test]
    fn resolve_relationship_target_handles_absolute() {
        assert_eq!(
            resolve_relationship_target("FixedDocumentSequence.fdseq", "/MetaData/PT.xml"),
            "MetaData/PT.xml"
        );
    }

    #[test]
    fn resolve_relationship_target_handles_relative_at_root() {
        assert_eq!(
            resolve_relationship_target("FixedDocumentSequence.fdseq", "MetaData/PT.xml"),
            "MetaData/PT.xml"
        );
    }

    #[test]
    fn resolve_relationship_target_handles_relative_in_subdir() {
        // Source part lives in /Documents/1/, relative target stays inside.
        assert_eq!(
            resolve_relationship_target("Documents/1/FixedDoc.fdoc", "Pages/1.fpage"),
            "Documents/1/Pages/1.fpage"
        );
    }

    #[test]
    fn find_relationship_target_is_case_insensitive_on_type_suffix() {
        let rels = br#"<Relationships xmlns="x">
  <Relationship Type="HTTP://EXAMPLE/PRINTTICKET" Target="MetaData/PT.xml" Id="r1"/>
</Relationships>"#;
        assert_eq!(
            find_relationship_target(rels, "printticket"),
            Some("MetaData/PT.xml".to_string())
        );
    }
}
