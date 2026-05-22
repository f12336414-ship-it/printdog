use crate::xps::opc::read_archive_entry;
use quick_xml::Reader;
use quick_xml::events::Event;
use std::io::Cursor;

const CORE_PROPERTIES_REL: &str = "metadata/core-properties";
const CORE_PROPERTY_TAGS: &[&str] = &["title", "subject", "identifier", "description", "keywords"];
const NAME_HINT_TAGS: &[&str] = &[
    "documentname",
    "document_name",
    "jobname",
    "job_name",
    "filename",
    "file_name",
    "originalfilename",
    "original_filename",
    "name",
];

pub fn extract_document_name(xps_bytes: &[u8]) -> Option<String> {
    let cursor = Cursor::new(xps_bytes);
    let mut archive = zip::ZipArchive::new(cursor).ok()?;

    if let Some(path) = core_properties_path(&mut archive) {
        if let Some(bytes) = read_archive_entry(&mut archive, &path) {
            if let Some(name) = parse_core_properties_name(&bytes) {
                return Some(name);
            }
        }
    }

    for candidate in [
        "docProps/core.xml",
        "Metadata/CoreProperties.psmdcp",
        "Metadata/core-properties.xml",
    ] {
        if let Some(bytes) = read_archive_entry(&mut archive, candidate) {
            if let Some(name) = parse_core_properties_name(&bytes) {
                return Some(name);
            }
        }
    }

    scan_metadata_entries(&mut archive)
}

fn scan_metadata_entries(archive: &mut zip::ZipArchive<Cursor<&[u8]>>) -> Option<String> {
    let mut candidates = Vec::new();
    for i in 0..archive.len() {
        let name = archive.by_index(i).ok()?.name().to_string();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".rels")
            || lower.ends_with(".xml")
            || lower.ends_with(".fdseq")
            || lower.ends_with(".fdoc")
            || lower.ends_with(".psmdcp")
        {
            candidates.push(name);
        }
    }

    for name in candidates {
        let Some(bytes) = read_archive_entry(archive, &name) else {
            continue;
        };
        if let Some(value) = parse_named_text(&bytes, NAME_HINT_TAGS) {
            return Some(value);
        }
        if let Some(value) = find_business_filename_in_text(&bytes) {
            return Some(value);
        }
    }
    None
}

fn core_properties_path(archive: &mut zip::ZipArchive<Cursor<&[u8]>>) -> Option<String> {
    let bytes = read_archive_entry(archive, "_rels/.rels")?;
    let xml = std::str::from_utf8(&bytes).ok()?;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) => {
                if local_name(&e.name().0).eq_ignore_ascii_case("Relationship") {
                    let rel_type = attr_value(&e, b"Type").unwrap_or_default();
                    if rel_type.to_ascii_lowercase().contains(CORE_PROPERTIES_REL) {
                        if let Some(target) = attr_value(&e, b"Target") {
                            return Some(target.trim_start_matches('/').to_string());
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
    None
}

fn parse_core_properties_name(bytes: &[u8]) -> Option<String> {
    parse_named_text(bytes, CORE_PROPERTY_TAGS)
}

fn parse_named_text(bytes: &[u8], wanted_tags: &[&str]) -> Option<String> {
    let xml = std::str::from_utf8(bytes).ok().map(strip_utf8_bom)?;
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut values: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_name(&e.name().0);
                let normalized = normalize_name(&tag);
                if wanted_tags
                    .iter()
                    .any(|wanted| normalized.eq_ignore_ascii_case(wanted))
                {
                    current = Some(normalized);
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(tag) = current.as_deref() {
                    if let Ok(text) = e.unescape() {
                        let value = clean_candidate(text.trim());
                        if let Some(value) = value {
                            values.push((tag.to_string(), value));
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                if let Some(tag) = current.as_deref() {
                    if normalize_name(&local_name(&e.name().0)).eq_ignore_ascii_case(tag) {
                        current = None;
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    wanted_tags.iter().find_map(|wanted| {
        values
            .iter()
            .find(|(tag, _)| tag.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.clone())
    })
}

fn find_business_filename_in_text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    text.split(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>'
                    | '"'
                    | '\''
                    | '='
                    | ';'
                    | ','
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '/'
                    | '\\'
                    | ':'
            )
    })
    .filter_map(clean_candidate)
    .find(|value| looks_like_business_filename(value))
}

fn clean_candidate(value: &str) -> Option<String> {
    let trimmed = value
        .trim()
        .trim_matches(|ch| matches!(ch, '/' | '\\' | ':' | '.' | '"' | '\''));
    let stem = trimmed
        .strip_suffix(".pdf")
        .or_else(|| trimmed.strip_suffix(".PDF"))
        .unwrap_or(trimmed);
    if stem.is_empty() || stem.len() > 180 {
        None
    } else {
        Some(stem.to_string())
    }
}

fn looks_like_business_filename(value: &str) -> bool {
    let hyphens = value.bytes().filter(|b| *b == b'-').count();
    let digits = value.bytes().filter(|b| b.is_ascii_digit()).count();
    let valid = value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    valid && hyphens >= 4 && digits >= 8
}

fn normalize_name(name: &str) -> String {
    name.chars()
        .filter(|ch| *ch != '-' && *ch != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

fn attr_value(e: &quick_xml::events::BytesStart<'_>, name: &[u8]) -> Option<String> {
    e.attributes().flatten().find_map(|attr| {
        if local_name(attr.key.as_ref()).eq_ignore_ascii_case(std::str::from_utf8(name).ok()?) {
            Some(String::from_utf8_lossy(attr.value.as_ref()).into_owned())
        } else {
            None
        }
    })
}

fn local_name(name: &[u8]) -> String {
    let raw = String::from_utf8_lossy(name);
    raw.rsplit(':').next().unwrap_or(&raw).to_string()
}

fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn build_xps(core_path: &str, core_xml: &str) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let cursor = Cursor::new(&mut out);
            let mut zip = zip::ZipWriter::new(cursor);
            let opts = SimpleFileOptions::default();
            zip.start_file("_rels/.rels", opts).unwrap();
            write!(
                zip,
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="/{core_path}" Id="r1"/>
</Relationships>"#
            )
            .unwrap();
            zip.start_file(core_path, opts).unwrap();
            zip.write_all(core_xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        out
    }

    fn build_xps_without_core_properties(path: &str, xml: &str) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let cursor = Cursor::new(&mut out);
            let mut zip = zip::ZipWriter::new(cursor);
            let opts = SimpleFileOptions::default();
            zip.start_file(path, opts).unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        out
    }

    #[test]
    fn extracts_title_from_core_properties() {
        let xps = build_xps(
            "docProps/core.xml",
            r#"<cp:coreProperties xmlns:cp="x" xmlns:dc="y"><dc:title>45535064-8-1-0000621107-2-5-0-10</dc:title></cp:coreProperties>"#,
        );
        assert_eq!(
            extract_document_name(&xps).as_deref(),
            Some("45535064-8-1-0000621107-2-5-0-10")
        );
    }

    #[test]
    fn falls_back_to_subject_when_title_missing() {
        let xps = build_xps(
            "Metadata/CoreProperties.psmdcp",
            r#"<cp:coreProperties xmlns:cp="x" xmlns:dc="y"><dc:subject>EMR-患者签名</dc:subject></cp:coreProperties>"#,
        );
        assert_eq!(extract_document_name(&xps).as_deref(), Some("EMR-患者签名"));
    }

    #[test]
    fn title_wins_even_when_subject_appears_first() {
        let xps = build_xps(
            "docProps/core.xml",
            r#"<cp:coreProperties xmlns:cp="x" xmlns:dc="y"><dc:subject>low-priority</dc:subject><dc:title>45535064-8-1-0000621107-2-5-0-10</dc:title></cp:coreProperties>"#,
        );
        assert_eq!(
            extract_document_name(&xps).as_deref(),
            Some("45535064-8-1-0000621107-2-5-0-10")
        );
    }

    #[test]
    fn scans_metadata_entries_for_document_name() {
        let xps = build_xps_without_core_properties(
            "Metadata/Job_PT.xml",
            r#"<PrintTicket><DocumentName>45535064-8-1-0000621107-2-5-10.pdf</DocumentName></PrintTicket>"#,
        );
        assert_eq!(
            extract_document_name(&xps).as_deref(),
            Some("45535064-8-1-0000621107-2-5-10")
        );
    }

    #[test]
    fn scans_xml_text_for_business_filename() {
        let xps = build_xps_without_core_properties(
            "Documents/1/FixedDocument.fdoc",
            r#"<FixedDocument>source=D:\JHCAServices\JHEmrPadOperaTool\PrintPdfTempFiles\45535064-8-1-0000621107-2-5-10.pdf</FixedDocument>"#,
        );
        assert_eq!(
            extract_document_name(&xps).as_deref(),
            Some("45535064-8-1-0000621107-2-5-10")
        );
    }
}
