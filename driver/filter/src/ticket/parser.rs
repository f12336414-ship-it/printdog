//! Minimal PrintTicket parser.
//!
//! PrintTicket schema:
//! https://learn.microsoft.com/windows/win32/printdocs/printticket
//!
//! We extract:
//! - PageMediaSize (width / height in microns → mm)
//! - PageOrientation (Portrait / Landscape)
//! - JobCopiesAllDocuments (count)
//! - PageOutputColor (Color / Monochrome)
//! - JobDuplexAllDocumentsContiguously (None / TwoSidedLong / TwoSidedShort)
//!
//! Everything else stays in the raw XML, which the daemon stores as ticket
//! metadata.

use crate::core::error::{FilterError, FilterResult};
use quick_xml::Reader;
use quick_xml::events::Event;

#[derive(Debug, Default, Clone)]
pub struct ParsedPrintTicket {
    pub paper_width_mm: Option<f64>,
    pub paper_height_mm: Option<f64>,
    pub orientation: Option<String>,
    pub copies: Option<u32>,
    pub color_mode: Option<String>,
    pub duplex: Option<String>,
}

/// Parse the bits we care about. Unknown / malformed elements are ignored,
/// not errored — the spooler may emit drivers' custom features we don't
/// understand and we want to keep printing.
///
/// The spooler ships paper dimensions in the PrintTicket two different
/// shapes depending on producer:
///
/// 1. `<ParameterInit name="psk:PageMediaSizeMediaSizeWidth"><Value>X</Value></ParameterInit>`
///    — used by some lower-level / synthetic producers.
/// 2. `<Feature name="psk:PageMediaSize"><Option name="psk:Letter"><ScoredProperty
///    name="psk:MediaSizeWidth"><Value>X</Value></ScoredProperty></Option></Feature>`
///    — what `PrintFilterPipelineSvc` actually emits in real Windows print
///    jobs (observed in P3-9 real-machine reports).
///
/// We accept both. Without (2) the real spooler path looked like the
/// driver had no paper size set, which falsified P3-9 §13 verification.
pub fn parse_minimal(xml: &str) -> FilterResult<ParsedPrintTicket> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = ParsedPrintTicket::default();
    let mut current_feature: Option<String> = None;
    let mut current_param_value_for: Option<String> = None;
    let mut current_scored_property: Option<String> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            // Both <Foo>...</Foo> and self-closing <Foo/> reach us. quick-xml
            // routes self-closing through Empty; we fold them together so a
            // self-closing <Option name="psk:Portrait"/> still applies.
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = local_name(&e.name().0);
                match local.as_str() {
                    "Feature" => {
                        current_feature = attr_value(&e, b"name");
                    }
                    "Option" => {
                        // Option only matters in the context of an enclosing
                        // Feature; we apply the (Feature, Option) pair here
                        // and discard Option once the inner content is gone.
                        if let (Some(feature), Some(option)) =
                            (current_feature.as_deref(), attr_value(&e, b"name"))
                        {
                            apply_feature_option(&mut out, feature, &option);
                        }
                    }
                    "ParameterInit" => {
                        current_param_value_for = attr_value(&e, b"name");
                    }
                    "ScoredProperty" => {
                        // `<ScoredProperty>` lives inside `<Option>` and
                        // carries a `<Value>` child. We capture the name so
                        // that the upcoming Text event can apply the value
                        // against the (Feature, ScoredProperty) pair.
                        current_scored_property = attr_value(&e, b"name");
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let local = local_name(&e.name().0);
                match local.as_str() {
                    "Feature" => {
                        current_feature = None;
                    }
                    "ParameterInit" => {
                        current_param_value_for = None;
                    }
                    "ScoredProperty" => {
                        current_scored_property = None;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(t)) => {
                let text = t
                    .unescape()
                    .map_err(|e| FilterError::BadInput(format!("PrintTicket text decode: {e}")))?
                    .into_owned();
                if let Some(name) = current_param_value_for.as_deref() {
                    apply_parameter(&mut out, name, &text);
                } else if let (Some(feature), Some(prop)) = (
                    current_feature.as_deref(),
                    current_scored_property.as_deref(),
                ) {
                    apply_scored_property(&mut out, feature, prop, &text);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(FilterError::BadInput(format!(
                    "PrintTicket XML at byte {}: {e}",
                    reader.error_position()
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(out)
}

fn apply_feature_option(out: &mut ParsedPrintTicket, feature: &str, option: &str) {
    let f = local_name(feature.as_bytes());
    let o = local_name(option.as_bytes());
    match f.as_str() {
        "PageOrientation" => {
            out.orientation = Some(o.to_lowercase());
        }
        "PageOutputColor" => {
            out.color_mode = Some(o.to_lowercase());
        }
        "JobDuplexAllDocumentsContiguously" => {
            out.duplex = Some(o.to_lowercase());
        }
        _ => {}
    }
}

fn apply_parameter(out: &mut ParsedPrintTicket, name: &str, text: &str) {
    let n = local_name(name.as_bytes());
    match n.as_str() {
        "JobCopiesAllDocuments" => {
            if let Ok(v) = text.trim().parse::<u32>() {
                out.copies = Some(v);
            }
        }
        "PageMediaSizeMediaSizeWidth" => {
            if let Ok(microns) = text.trim().parse::<f64>() {
                out.paper_width_mm = Some(microns / 1000.0);
            }
        }
        "PageMediaSizeMediaSizeHeight" => {
            if let Ok(microns) = text.trim().parse::<f64>() {
                out.paper_height_mm = Some(microns / 1000.0);
            }
        }
        _ => {}
    }
}

/// Real spooler shape: `<Feature name="psk:PageMediaSize"><Option><ScoredProperty
/// name="psk:MediaSizeWidth"><Value>X</Value></ScoredProperty>`. The dimension
/// is the inner `<Value>` text and is in microns (1/1000 mm).
fn apply_scored_property(out: &mut ParsedPrintTicket, feature: &str, prop: &str, text: &str) {
    let f = local_name(feature.as_bytes());
    if f != "PageMediaSize" {
        return;
    }
    let p = local_name(prop.as_bytes());
    let microns: f64 = match text.trim().parse() {
        Ok(v) => v,
        Err(_) => return,
    };
    match p.as_str() {
        "MediaSizeWidth" => out.paper_width_mm = Some(microns / 1000.0),
        "MediaSizeHeight" => out.paper_height_mm = Some(microns / 1000.0),
        _ => {}
    }
}

/// Strip an XML namespace prefix (e.g., `psk:PageOrientation` → `PageOrientation`).
fn local_name(qname: &[u8]) -> String {
    let s = std::str::from_utf8(qname).unwrap_or_default();
    s.rsplit_once(':')
        .map(|(_, name)| name)
        .unwrap_or(s)
        .to_string()
}

fn attr_value(elem: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    elem.attributes().with_checks(false).find_map(|a| match a {
        Ok(attr) if attr.key.0 == key => Some(String::from_utf8_lossy(&attr.value).to_string()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
<psf:PrintTicket xmlns:psf="x" xmlns:psk="y">
  <psf:Feature name="psk:PageOrientation">
    <psf:Option name="psk:Portrait"/>
  </psf:Feature>
  <psf:Feature name="psk:PageOutputColor">
    <psf:Option name="psk:Color"/>
  </psf:Feature>
  <psf:ParameterInit name="psk:JobCopiesAllDocuments">
    <psf:Value>3</psf:Value>
  </psf:ParameterInit>
  <psf:ParameterInit name="psk:PageMediaSizeMediaSizeWidth">
    <psf:Value>210000</psf:Value>
  </psf:ParameterInit>
  <psf:ParameterInit name="psk:PageMediaSizeMediaSizeHeight">
    <psf:Value>297000</psf:Value>
  </psf:ParameterInit>
</psf:PrintTicket>"#;

    #[test]
    fn parses_orientation_color_copies_paper() {
        let parsed = parse_minimal(SAMPLE).unwrap();
        assert_eq!(parsed.orientation.as_deref(), Some("portrait"));
        assert_eq!(parsed.color_mode.as_deref(), Some("color"));
        assert_eq!(parsed.copies, Some(3));
        assert_eq!(parsed.paper_width_mm, Some(210.0));
        assert_eq!(parsed.paper_height_mm, Some(297.0));
    }

    #[test]
    fn ignores_unknown_features() {
        let xml = r#"<x><Feature name="psk:Mystery"><Option name="psk:Foo"/></Feature></x>"#;
        let parsed = parse_minimal(xml).unwrap();
        assert!(parsed.orientation.is_none());
    }

    #[test]
    fn empty_input_returns_default() {
        let parsed = parse_minimal("<x/>").unwrap();
        assert!(parsed.orientation.is_none());
        assert!(parsed.copies.is_none());
    }

    #[test]
    fn malformed_xml_errors() {
        assert!(parse_minimal("<not closed").is_err());
    }

    /// Real spooler shape (observed in P3-9 §13 real-machine reports):
    /// PageMediaSize ships dimensions inside `<Option><ScoredProperty>`
    /// rather than `<ParameterInit>`. The parser must accept both.
    #[test]
    fn parses_real_spooler_pagemediasize_via_scored_property() {
        let xml = r##"<?xml version="1.0"?>
<psf:PrintTicket xmlns:psf="x" xmlns:psk="y" xmlns:xsd="z" xmlns:xsi="zz">
  <psf:Feature name="psk:PageMediaSize">
    <psf:Option name="psk:NorthAmericaLetter">
      <psf:ScoredProperty name="psk:MediaSizeWidth">
        <psf:Value xsi:type="xsd:integer">215900</psf:Value>
      </psf:ScoredProperty>
      <psf:ScoredProperty name="psk:MediaSizeHeight">
        <psf:Value xsi:type="xsd:integer">279400</psf:Value>
      </psf:ScoredProperty>
    </psf:Option>
  </psf:Feature>
</psf:PrintTicket>"##;
        let parsed = parse_minimal(xml).unwrap();
        assert_eq!(parsed.paper_width_mm, Some(215.9));
        assert_eq!(parsed.paper_height_mm, Some(279.4));
    }

    /// Both shapes must coexist: a single PrintTicket carrying paper dims
    /// in the new spooler shape AND copies in the old `<ParameterInit>`
    /// shape should yield both.
    #[test]
    fn parses_mixed_scored_property_and_parameter_init_shapes() {
        let xml = r##"<?xml version="1.0"?>
<psf:PrintTicket xmlns:psf="x" xmlns:psk="y" xmlns:xsd="z" xmlns:xsi="zz">
  <psf:ParameterInit name="psk:JobCopiesAllDocuments">
    <psf:Value xsi:type="xsd:integer">3</psf:Value>
  </psf:ParameterInit>
  <psf:Feature name="psk:PageMediaSize">
    <psf:Option name="psk:NorthAmericaLetter">
      <psf:ScoredProperty name="psk:MediaSizeWidth">
        <psf:Value xsi:type="xsd:integer">215900</psf:Value>
      </psf:ScoredProperty>
      <psf:ScoredProperty name="psk:MediaSizeHeight">
        <psf:Value xsi:type="xsd:integer">279400</psf:Value>
      </psf:ScoredProperty>
    </psf:Option>
  </psf:Feature>
  <psf:Feature name="psk:PageOrientation">
    <psf:Option name="psk:Landscape"/>
  </psf:Feature>
</psf:PrintTicket>"##;
        let parsed = parse_minimal(xml).unwrap();
        assert_eq!(parsed.paper_width_mm, Some(215.9));
        assert_eq!(parsed.paper_height_mm, Some(279.4));
        assert_eq!(parsed.copies, Some(3));
        assert_eq!(parsed.orientation.as_deref(), Some("landscape"));
    }

    /// `<ScoredProperty>` outside the `psk:PageMediaSize` feature must NOT
    /// pollute the paper-size fields. e.g. PageResolution carries
    /// MediaSizeWidth-shaped properties that aren't paper dimensions.
    #[test]
    fn scored_property_outside_pagemediasize_is_ignored_for_paper() {
        let xml = r##"<?xml version="1.0"?>
<psf:PrintTicket xmlns:psf="x" xmlns:psk="y" xmlns:xsd="z" xmlns:xsi="zz">
  <psf:Feature name="psk:PageResolution">
    <psf:Option name="psk:Default">
      <psf:ScoredProperty name="psk:ResolutionX">
        <psf:Value xsi:type="xsd:integer">600</psf:Value>
      </psf:ScoredProperty>
    </psf:Option>
  </psf:Feature>
</psf:PrintTicket>"##;
        let parsed = parse_minimal(xml).unwrap();
        assert!(parsed.paper_width_mm.is_none());
        assert!(parsed.paper_height_mm.is_none());
    }
}
