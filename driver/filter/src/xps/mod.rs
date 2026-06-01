//! XPS streaming reader and content extraction.
//!
//! P1 only used `reader::XpsPassthroughReader` to forward raw spool bytes
//! to the daemon. Starting in P2-3 we additionally:
//!
//! * Walk the OPC central directory to count and pull individual
//!   FixedPage XML streams out of the package (`page_count`,
//!   `page_extract`).
//! * Parse a FixedPage XML into typed `<Glyphs>` runs and `<Path>`
//!   image-fill references, folding `<Canvas RenderTransform=…>` into the
//!   element coordinates so renderers don't need to know about the CTM
//!   stack (`glyphs`, `transform`).
//! * Resolve `FontUri` and `ImageSource` against the OPC package, including
//!   ODTTF deobfuscation for embedded fonts (`fonts`, `images`).

pub mod document_name;
pub mod fonts;
pub mod glyphs;
pub mod images;
pub(crate) mod opc;
pub mod page_count;
pub mod page_extract;
pub mod print_ticket;
pub mod reader;
pub mod transform;

pub use document_name::extract_document_name;
pub use fonts::{FontMetrics, parse_font_metrics, resolve_font};
pub use glyphs::{
    FixedPage, GlyphAdvance, GlyphRun, ImageRef, StrokePath, parse_fixed_page, parse_indices,
    px_to_pt,
};
pub use images::{ImageFormat, ResolvedImage, resolve_image};
pub use opc::normalize_piecewise_package;
pub use page_count::count_pages;
pub use page_extract::extract_fixed_page_xml;
pub use print_ticket::extract_print_ticket_xml;
pub use reader::XpsPassthroughReader;
pub use transform::{Affine, parse_matrix};
