//! FixedPage XML parser — extracts text-bearing `<Glyphs>` runs and
//! `<Path>` image fills from a single XPS FixedPage XML stream, folding
//! enclosing `<Canvas RenderTransform=…>` matrices into element coordinates.
//!
//! Scope (P2-3-B → P2-3-E):
//!
//! * Pull `Width` / `Height` from the `<FixedPage>` root.
//! * For each `<Glyphs>` element: capture `OriginX`, `OriginY`,
//!   `UnicodeString`, `FontRenderingEmSize`, `Fill`, `FontUri`, `Indices`,
//!   and the inline `RenderTransform` if any.
//! * For each `<Path>` element whose fill is an `<ImageBrush>`: capture the
//!   bounding rectangle (from `Data="M x y h w v -h Z"` or the brush
//!   `Viewbox` / `Viewport` attributes) and the `ImageSource` URI.
//! * Maintain a CTM stack as we descend `<Canvas>` elements (with their own
//!   `RenderTransform=` attribute or nested `<Canvas.RenderTransform>`).
//!   Element coordinates emitted by this parser are already in the
//!   FixedPage's own coordinate system, so callers don't need to know about
//!   transforms.
//!
//! NOT in scope here:
//!
//! * `Indices` glyph-cluster expansion. The raw `Indices` string is captured
//!   so the renderer can lay out CJK runs with explicit advances later if it
//!   needs to; the default codepath in `pdf::pdfium` lets pdfium use its own
//!   font metrics, which is correct for the common single-cluster case.
//! * Path geometry beyond simple axis-aligned rectangles for image fills.
//!   Vector paths (lines / Bézier) lower fidelity gracefully — they don't
//!   render in P2-3-D, but pages with vector decoration around text still
//!   place the text correctly.
//!
//! Errors: malformed XML returns `Err`; missing `<Glyphs>` is fine
//! (returns empty vectors).

use crate::core::error::{FilterError, FilterResult};
use crate::xps::transform::{Affine, parse_matrix};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

/// A single text run extracted from `<Glyphs>`.
///
/// XPS uses px (1/96 inch). PDF uses pt (1/72 inch). Conversion is the
/// caller's job; this struct stays in source units.
///
/// `origin_x_px` / `origin_y_px` are the **already-transformed** position of
/// the run's anchor in page coordinates — the parser folds in the enclosing
/// Canvas CTM stack so rendering doesn't have to.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphRun {
    pub origin_x_px: f32,
    pub origin_y_px: f32,
    pub font_em_size_px: f32,
    pub unicode_string: String,
    /// `#AARRGGBB` or `#RRGGBB`; `None` if not specified (defaults to black).
    pub fill: Option<String>,
    /// XPS FontUri (relative or absolute within the OPC package). The
    /// renderer resolves this against the package via [`crate::xps::fonts`].
    /// `None` falls back to the renderer's built-in font.
    pub font_uri: Option<String>,
    /// Raw `Indices=` attribute. Format: `g1[(c1:n1)],a1[,o1[,b1]];…`.
    /// Captured as-is for renderers that need cluster/advance fidelity;
    /// `None` if the run uses default font metrics.
    pub indices: Option<String>,
    /// Approximate uniform scale picked up from the enclosing Canvas chain.
    /// Renderers that don't support transforming the whole text object can
    /// at least scale the em size by this factor so transformed text is the
    /// right size.
    pub ctm_scale: f32,
}

/// A single `<Path>` whose `Fill` is an `<ImageBrush>`. The brush's
/// `ImageSource` is captured along with the page-coordinate rectangle the
/// brush is applied over.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageRef {
    /// XPS image part URI, e.g. `/Resources/Images/{guid}.jpg`.
    pub source_uri: String,
    /// Top-left in page coordinates (XPS px, post-CTM).
    pub x_px: f32,
    pub y_px: f32,
    pub width_px: f32,
    pub height_px: f32,
}

/// One parsed FixedPage.
#[derive(Debug, Default, Clone)]
pub struct FixedPage {
    pub width_px: f32,
    pub height_px: f32,
    pub glyph_runs: Vec<GlyphRun>,
    pub images: Vec<ImageRef>,
}

/// XPS-px → PDF-pt.
pub fn px_to_pt(px: f32) -> f32 {
    px * (72.0 / 96.0)
}

/// Parser-internal: track the active CTM as we descend `<Canvas>` elements,
/// plus a small lookahead state machine for `<Canvas.RenderTransform>` /
/// `<Path.Fill>` / `<ImageBrush>` so we don't re-walk the document.
struct ParserState {
    /// CTM stack — top is the active CTM at the current depth. Each `<Canvas>`
    /// pushes its composed CTM and pops on its corresponding end tag.
    ctm: Vec<Affine>,
    /// Pending RenderTransform read from a child `<Canvas.RenderTransform>`
    /// element — applied to the next outer Canvas if present.
    pending_canvas_transform: Option<Affine>,
    /// Inside a `<Canvas.RenderTransform>` block — the next `<MatrixTransform>`
    /// is for the enclosing Canvas.
    in_canvas_render_transform: bool,
    /// Current Path bounds + transform when inside a `<Path>` whose fill is
    /// an `<ImageBrush>`. We only know it's an image-bearing path after we
    /// see the brush, so we stash the geometry we found on the `<Path>` open
    /// tag here and commit only when an `<ImageBrush>` lands.
    pending_path: Option<PendingPath>,
    /// Inside `<Path.Fill>` — the next nested element is the brush.
    in_path_fill: bool,
}

#[derive(Default)]
struct PendingPath {
    /// Path-level CTM (Path's own RenderTransform composed with parent CTM).
    ctm: Affine,
    /// Bounding rect parsed from `Data="M x y h w v -h Z"` (in path-local
    /// coords, before `ctm`).
    rect: Option<Rect>,
}

#[derive(Default, Clone, Copy)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl ParserState {
    fn new() -> Self {
        Self {
            ctm: vec![Affine::IDENTITY],
            pending_canvas_transform: None,
            in_canvas_render_transform: false,
            pending_path: None,
            in_path_fill: false,
        }
    }

    fn current(&self) -> Affine {
        *self.ctm.last().unwrap_or(&Affine::IDENTITY)
    }
}

/// Parse one FixedPage XML stream into [`FixedPage`].
pub fn parse_fixed_page(xml: &str) -> FilterResult<FixedPage> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = FixedPage::default();
    let mut buf = Vec::new();
    let mut state = ParserState::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                handle_open(&e, &mut state, &mut out, /*self_close=*/ false);
            }
            Ok(Event::Empty(e)) => {
                handle_open(&e, &mut state, &mut out, /*self_close=*/ true);
            }
            Ok(Event::End(e)) => {
                handle_close(&e, &mut state, &mut out);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(FilterError::BadInput(format!(
                    "FixedPage XML at byte {}: {e}",
                    reader.error_position()
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(out)
}

fn handle_open(e: &BytesStart<'_>, state: &mut ParserState, out: &mut FixedPage, self_close: bool) {
    let local = local_name(&e.name().0);
    match local.as_str() {
        "FixedPage" => {
            if let Some(w) = attr_f32(e, b"Width") {
                out.width_px = w;
            }
            if let Some(h) = attr_f32(e, b"Height") {
                out.height_px = h;
            }
        }
        "Canvas" => {
            // Inline RenderTransform attribute beats the
            // <Canvas.RenderTransform> child for this open. The child gets
            // applied when we see <MatrixTransform Matrix="…"/> below.
            let inline = attr_string(e, b"RenderTransform").and_then(|s| parse_matrix(&s));
            let parent = state.current();
            let new_ctm = match inline {
                Some(t) => parent.compose(t),
                None => parent,
            };
            state.ctm.push(new_ctm);
            state.pending_canvas_transform = None;
            // <Canvas …/> with no children shouldn't push a frame — pop
            // immediately so the stack stays balanced.
            if self_close {
                state.ctm.pop();
            }
        }
        "Canvas.RenderTransform" if !self_close => {
            state.in_canvas_render_transform = true;
        }
        "MatrixTransform" if state.in_canvas_render_transform => {
            if let Some(s) = attr_string(e, b"Matrix") {
                if let Some(t) = parse_matrix(&s) {
                    // Recompose the topmost Canvas CTM = parent ∘ t.
                    let len = state.ctm.len();
                    if len >= 1 {
                        let parent = if len >= 2 {
                            state.ctm[len - 2]
                        } else {
                            Affine::IDENTITY
                        };
                        state.ctm[len - 1] = parent.compose(t);
                    }
                }
            }
        }
        "Glyphs" => {
            let unicode = attr_string(e, b"UnicodeString").unwrap_or_default();
            // XPS spec allows empty UnicodeString (e.g. for glyph-cluster
            // -only runs); skip them.
            if unicode.is_empty() {
                return;
            }
            let inline = attr_string(e, b"RenderTransform").and_then(|s| parse_matrix(&s));
            let local_ctm = match inline {
                Some(t) => state.current().compose(t),
                None => state.current(),
            };
            let raw_x = attr_f32(e, b"OriginX").unwrap_or(0.0);
            let raw_y = attr_f32(e, b"OriginY").unwrap_or(0.0);
            let (x, y) = local_ctm.apply(raw_x, raw_y);
            out.glyph_runs.push(GlyphRun {
                origin_x_px: x,
                origin_y_px: y,
                font_em_size_px: attr_f32(e, b"FontRenderingEmSize").unwrap_or(12.0),
                unicode_string: unicode,
                fill: attr_string(e, b"Fill"),
                font_uri: attr_string(e, b"FontUri"),
                indices: attr_string(e, b"Indices"),
                ctm_scale: local_ctm.approx_uniform_scale(),
            });
        }
        "Path" if !self_close => {
            let inline = attr_string(e, b"RenderTransform").and_then(|s| parse_matrix(&s));
            let path_ctm = match inline {
                Some(t) => state.current().compose(t),
                None => state.current(),
            };
            let rect = attr_string(e, b"Data").and_then(|d| parse_path_rect(&d));
            state.pending_path = Some(PendingPath {
                ctm: path_ctm,
                rect,
            });
        }
        "Path.Fill" if state.pending_path.is_some() => {
            state.in_path_fill = true;
        }
        "ImageBrush" if state.in_path_fill => {
            if let Some(pp) = state.pending_path.as_ref() {
                if let Some(uri) = attr_string(e, b"ImageSource") {
                    // Prefer Path's own Data rect if we parsed one; otherwise
                    // fall back to the brush's Viewport (which sometimes
                    // carries the placement on its own).
                    let src_rect = pp
                        .rect
                        .or_else(|| attr_string(e, b"Viewport").and_then(|s| parse_rect_quad(&s)));
                    if let Some(rect) = src_rect {
                        // Apply path CTM to all 4 corners and fit an axis-
                        // aligned bounding rect — sufficient for image
                        // placement without rotation, which is the common
                        // print case. Rotated image fills will land in their
                        // bounding box (visually close enough until P2-3 v2).
                        let pts = [
                            pp.ctm.apply(rect.x, rect.y),
                            pp.ctm.apply(rect.x + rect.w, rect.y),
                            pp.ctm.apply(rect.x, rect.y + rect.h),
                            pp.ctm.apply(rect.x + rect.w, rect.y + rect.h),
                        ];
                        let xs = [pts[0].0, pts[1].0, pts[2].0, pts[3].0];
                        let ys = [pts[0].1, pts[1].1, pts[2].1, pts[3].1];
                        let xmin = xs.iter().cloned().fold(f32::INFINITY, f32::min);
                        let xmax = xs.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
                        let ymin = ys.iter().cloned().fold(f32::INFINITY, f32::min);
                        let ymax = ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
                        out.images.push(ImageRef {
                            source_uri: uri,
                            x_px: xmin,
                            y_px: ymin,
                            width_px: (xmax - xmin).max(0.0),
                            height_px: (ymax - ymin).max(0.0),
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

fn handle_close(
    e: &quick_xml::events::BytesEnd<'_>,
    state: &mut ParserState,
    _out: &mut FixedPage,
) {
    let local = local_name(&e.name().0);
    match local.as_str() {
        "Canvas" => {
            state.ctm.pop();
        }
        "Canvas.RenderTransform" => {
            state.in_canvas_render_transform = false;
        }
        "Path" => {
            state.pending_path = None;
            state.in_path_fill = false;
        }
        "Path.Fill" => {
            state.in_path_fill = false;
        }
        _ => {}
    }
}

/// Parse the `Data` attribute of an `<Path>` when it draws an axis-aligned
/// rectangle (the dominant pattern XPS producers emit for image fills):
/// `M x,y H x+w V y+h H x Z`, or the relative variant
/// `M x,y h w v dh h -w Z`. Returns `None` for anything we don't recognize.
///
/// XPS Path Data is a non-trivial mini-language; we deliberately match only
/// the rectangle shape used by image brushes. Anything else means the image
/// won't be placed in this pass; the surrounding text still renders fine.
fn parse_path_rect(data: &str) -> Option<Rect> {
    // Tokenize: split on whitespace + commas, keep one-letter command tokens.
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in data.chars() {
        if ch.is_ascii_alphabetic() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            tokens.push(ch.to_string());
        } else if ch == ',' || ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }

    // We expect tokens like: M, <x>, <y>, [H|h], <x2|w>, [V|v], <y2|h>,
    // [H|h], <x or 0>, [Z|z]. Many small variations; do a simple walk and
    // accept the first complete rectangle.
    let mut x = None::<f32>;
    let mut y = None::<f32>;
    let mut w = None::<f32>;
    let mut h = None::<f32>;
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "M" if x.is_none() => {
                x = tokens.get(i + 1).and_then(|s| s.parse().ok());
                y = tokens.get(i + 2).and_then(|s| s.parse().ok());
                i += 3;
            }
            "L" if x.is_some() && y.is_some() => {
                // Absolute LineTo. After M, two L commands (one horizontal,
                // one vertical) plus a Z form a rect. Capture the second L
                // to derive width/height.
                let nx: f32 = tokens.get(i + 1).and_then(|s| s.parse().ok())?;
                let ny: f32 = tokens.get(i + 2).and_then(|s| s.parse().ok())?;
                let bx = x.unwrap();
                let by = y.unwrap();
                if (ny - by).abs() < 1e-3 {
                    w = Some(nx - bx);
                } else if (nx - bx).abs() < 1e-3 {
                    h = Some(ny - by);
                }
                i += 3;
            }
            "H" => {
                let v: f32 = tokens.get(i + 1).and_then(|s| s.parse().ok())?;
                // First H sets the rect width; the closing `H back-to-start`
                // command at the end of a rectangle path is a no-op for our
                // purposes and would zero out `w` if we let it through.
                if w.is_none() {
                    w = Some(v - x.unwrap_or(0.0));
                }
                i += 2;
            }
            "h" => {
                let v: f32 = tokens.get(i + 1).and_then(|s| s.parse().ok())?;
                if w.is_none() {
                    w = Some(v);
                }
                i += 2;
            }
            "V" => {
                let v: f32 = tokens.get(i + 1).and_then(|s| s.parse().ok())?;
                if h.is_none() {
                    h = Some(v - y.unwrap_or(0.0));
                }
                i += 2;
            }
            "v" => {
                let v: f32 = tokens.get(i + 1).and_then(|s| s.parse().ok())?;
                if h.is_none() {
                    h = Some(v);
                }
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    Some(Rect {
        x: x?,
        y: y?,
        w: w?.abs(),
        h: h?.abs(),
    })
}

/// Parse `Viewport="x,y,w,h"` from an ImageBrush.
fn parse_rect_quad(s: &str) -> Option<Rect> {
    let parts: Vec<f32> = s.split(',').filter_map(|p| p.trim().parse().ok()).collect();
    if parts.len() == 4 {
        Some(Rect {
            x: parts[0],
            y: parts[1],
            w: parts[2],
            h: parts[3],
        })
    } else {
        None
    }
}

fn local_name(qname: &[u8]) -> String {
    let s = std::str::from_utf8(qname).unwrap_or_default();
    s.rsplit_once(':')
        .map(|(_, name)| name)
        .unwrap_or(s)
        .to_string()
}

fn attr_string(elem: &quick_xml::events::BytesStart, key: &[u8]) -> Option<String> {
    elem.attributes().with_checks(false).find_map(|a| match a {
        Ok(attr) if attr.key.0 == key => Some(String::from_utf8_lossy(&attr.value).to_string()),
        _ => None,
    })
}

fn attr_f32(elem: &quick_xml::events::BytesStart, key: &[u8]) -> Option<f32> {
    attr_string(elem, key).and_then(|s| s.trim().parse::<f32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FPAGE_HELLO: &str = r##"<?xml version="1.0" encoding="utf-8"?>
<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06"
           Width="793.700787402" Height="1122.51968504"
           xml:lang="und">
  <Glyphs OriginX="100" OriginY="200"
          UnicodeString="Hello, World"
          FontUri="/Resources/Fonts/segoe.odttf"
          FontRenderingEmSize="12"
          Fill="#FF000000" />
</FixedPage>"##;

    const FPAGE_TWO_RUNS: &str = r##"<FixedPage Width="793.7" Height="1122.5">
  <Canvas>
    <Glyphs OriginX="50" OriginY="80" UnicodeString="line one"
            FontRenderingEmSize="14" />
    <Glyphs OriginX="50" OriginY="120" UnicodeString="line two"
            FontRenderingEmSize="14" Fill="#FF112233" />
    <Glyphs OriginX="50" OriginY="160" UnicodeString=""
            FontRenderingEmSize="14" />
  </Canvas>
</FixedPage>"##;

    #[test]
    fn parses_page_dimensions_and_single_glyph() {
        let page = parse_fixed_page(FPAGE_HELLO).unwrap();
        assert!((page.width_px - 793.700787402).abs() < 1e-3);
        assert!((page.height_px - 1122.51968504).abs() < 1e-3);
        assert_eq!(page.glyph_runs.len(), 1);
        let g = &page.glyph_runs[0];
        assert_eq!(g.unicode_string, "Hello, World");
        assert_eq!(g.origin_x_px, 100.0);
        assert_eq!(g.origin_y_px, 200.0);
        assert_eq!(g.font_em_size_px, 12.0);
        assert_eq!(g.fill.as_deref(), Some("#FF000000"));
        assert_eq!(g.font_uri.as_deref(), Some("/Resources/Fonts/segoe.odttf"));
        assert!(g.indices.is_none());
    }

    #[test]
    fn parses_multiple_runs_skips_empty_unicode() {
        let page = parse_fixed_page(FPAGE_TWO_RUNS).unwrap();
        assert_eq!(page.glyph_runs.len(), 2);
        assert_eq!(page.glyph_runs[0].unicode_string, "line one");
        assert_eq!(page.glyph_runs[1].unicode_string, "line two");
        assert_eq!(page.glyph_runs[1].fill.as_deref(), Some("#FF112233"));
        assert!(page.glyph_runs[0].fill.is_none());
    }

    #[test]
    fn empty_fpage_returns_empty_runs() {
        let xml = r#"<FixedPage Width="100" Height="200"/>"#;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.glyph_runs.len(), 0);
        assert_eq!(page.width_px, 100.0);
        assert_eq!(page.height_px, 200.0);
    }

    #[test]
    fn malformed_xml_errors() {
        assert!(parse_fixed_page("<FixedPage").is_err());
    }

    #[test]
    fn px_to_pt_conversion_matches_inch_ratio() {
        let pt = px_to_pt(96.0);
        assert!((pt - 72.0).abs() < 1e-3, "got {pt}");
        let pt = px_to_pt(793.7);
        assert!((pt - 595.275).abs() < 0.05, "got {pt}");
    }

    #[test]
    fn canvas_render_transform_translates_glyph_origin() {
        let xml = r##"<FixedPage Width="800" Height="1000">
            <Canvas RenderTransform="1,0,0,1,40,60">
              <Glyphs OriginX="10" OriginY="20"
                      UnicodeString="X" FontRenderingEmSize="12" />
            </Canvas>
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.glyph_runs.len(), 1);
        let g = &page.glyph_runs[0];
        assert!((g.origin_x_px - 50.0).abs() < 1e-3);
        assert!((g.origin_y_px - 80.0).abs() < 1e-3);
    }

    #[test]
    fn nested_canvas_transforms_compose() {
        let xml = r##"<FixedPage Width="800" Height="1000">
            <Canvas RenderTransform="1,0,0,1,10,20">
              <Canvas RenderTransform="2,0,0,2,5,5">
                <Glyphs OriginX="3" OriginY="4"
                        UnicodeString="Y" FontRenderingEmSize="12" />
              </Canvas>
            </Canvas>
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.glyph_runs.len(), 1);
        let g = &page.glyph_runs[0];
        // Inner: scale 2, then translate (5,5): (3,4) → (11,13).
        // Outer: translate (10,20): (11,13) → (21,33).
        assert!((g.origin_x_px - 21.0).abs() < 1e-3, "x = {}", g.origin_x_px);
        assert!((g.origin_y_px - 33.0).abs() < 1e-3, "y = {}", g.origin_y_px);
        // Uniform scale picked up correctly.
        assert!((g.ctm_scale - 2.0).abs() < 1e-3, "scale = {}", g.ctm_scale);
    }

    #[test]
    fn child_canvas_render_transform_element_composes() {
        let xml = r##"<FixedPage Width="800" Height="1000">
            <Canvas>
              <Canvas.RenderTransform>
                <MatrixTransform Matrix="1,0,0,1,7,9"/>
              </Canvas.RenderTransform>
              <Glyphs OriginX="0" OriginY="0"
                      UnicodeString="Z" FontRenderingEmSize="12" />
            </Canvas>
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.glyph_runs.len(), 1);
        let g = &page.glyph_runs[0];
        assert!((g.origin_x_px - 7.0).abs() < 1e-3);
        assert!((g.origin_y_px - 9.0).abs() < 1e-3);
    }

    #[test]
    fn glyphs_indices_attribute_captured_raw() {
        let xml = r##"<FixedPage Width="100" Height="200">
            <Glyphs OriginX="0" OriginY="0" UnicodeString="ab"
                    FontRenderingEmSize="12"
                    Indices="61,500;62,520" />
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.glyph_runs.len(), 1);
        assert_eq!(page.glyph_runs[0].indices.as_deref(), Some("61,500;62,520"));
    }

    #[test]
    fn path_with_image_brush_emits_image_ref() {
        let xml = r##"<FixedPage Width="800" Height="1000">
            <Path Data="M 100,200 H 300 V 400 H 100 Z">
              <Path.Fill>
                <ImageBrush ImageSource="/Resources/Images/0.jpg"
                            Viewbox="0,0,200,200" Viewport="100,200,200,200"
                            ViewboxUnits="Absolute" ViewportUnits="Absolute" />
              </Path.Fill>
            </Path>
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.images.len(), 1);
        let img = &page.images[0];
        assert_eq!(img.source_uri, "/Resources/Images/0.jpg");
        assert!((img.x_px - 100.0).abs() < 1e-3);
        assert!((img.y_px - 200.0).abs() < 1e-3);
        assert!((img.width_px - 200.0).abs() < 1e-3);
        assert!((img.height_px - 200.0).abs() < 1e-3);
    }

    #[test]
    fn canvas_transform_applies_to_image_rect() {
        let xml = r##"<FixedPage Width="800" Height="1000">
            <Canvas RenderTransform="1,0,0,1,50,60">
              <Path Data="M 0,0 H 100 V 200 H 0 Z">
                <Path.Fill>
                  <ImageBrush ImageSource="/Resources/Images/0.jpg"
                              Viewbox="0,0,100,200" Viewport="0,0,100,200" />
                </Path.Fill>
              </Path>
            </Canvas>
          </FixedPage>"##;
        let page = parse_fixed_page(xml).unwrap();
        assert_eq!(page.images.len(), 1);
        let img = &page.images[0];
        assert!((img.x_px - 50.0).abs() < 1e-3, "x = {}", img.x_px);
        assert!((img.y_px - 60.0).abs() < 1e-3, "y = {}", img.y_px);
        assert!((img.width_px - 100.0).abs() < 1e-3);
        assert!((img.height_px - 200.0).abs() < 1e-3);
    }

    #[test]
    fn parse_path_rect_with_h_v_commands() {
        let r = parse_path_rect("M 100,200 H 300 V 400 H 100 Z").unwrap();
        assert!((r.x - 100.0).abs() < 1e-3);
        assert!((r.y - 200.0).abs() < 1e-3);
        assert!((r.w - 200.0).abs() < 1e-3);
        assert!((r.h - 200.0).abs() < 1e-3);
    }

    #[test]
    fn parse_path_rect_with_relative_commands() {
        let r = parse_path_rect("M 50,60 h 80 v 90 h -80 Z").unwrap();
        assert!((r.x - 50.0).abs() < 1e-3);
        assert!((r.y - 60.0).abs() < 1e-3);
        assert!((r.w - 80.0).abs() < 1e-3);
        assert!((r.h - 90.0).abs() < 1e-3);
    }
}
