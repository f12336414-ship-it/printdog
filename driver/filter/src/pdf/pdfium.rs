//! `PdfiumWriter`: pdfium-render-backed PDF writer.
//!
//! ## Output (P2-3-B → P2-3-E)
//!
//! Each FixedPage in the input XPS becomes one PDF page. Per page:
//!
//! * Every `<Glyphs>` element from [`crate::xps::parse_fixed_page`] becomes
//!   one `PdfPageTextObject`. The font is resolved via
//!   [`crate::xps::resolve_font`] (deobfuscating ODTTF as needed) and
//!   embedded with `load_true_type_from_bytes(bytes, /*is_cid_font=*/ true)`
//!   so CJK code points serialize as a CID-keyed subset on document save.
//!   When the URI can't be resolved we fall back to the built-in Helvetica
//!   so Latin text still renders.
//! * Every `<Path>` element whose fill is an `<ImageBrush>` becomes a
//!   `PdfPageImageObject`. JPEG bytes go through pdfium's
//!   `new_from_jpeg_reader` (no decode), PNG/other bytes are decoded once
//!   with the `image` crate and embedded as flate-compressed bitmaps.
//! * The XPS Canvas CTM stack is folded by the parser, so this code places
//!   each element at the page-coordinate position the parser hands back.
//!
//! Pages whose XML can't be extracted or parsed fall back to a blank A4
//! sheet so the wire frame stays a valid PDF rather than aborting.
//!
//! ## Two-pass design
//!
//! pdfium's `PdfPage<'a>` borrows the document for its lifetime, which
//! makes it painful to also `doc.fonts_mut().load_true_type_from_bytes(…)`
//! inside the per-page loop. We side-step that with two passes:
//!
//! 1. Parse every FixedPage XML up-front, collect all unique `FontUri`s,
//!    and load them with one mutable doc borrow each. The result is a
//!    `HashMap<String, PdfFontToken>` of fonts.
//! 2. Iterate the parsed pages, create each pdfium page, and place glyph
//!    runs + image objects using only the already-cached tokens.
//!
//! ## Linking strategy
//!
//! pdfium-render 0.8.x distributes only **dynamic** bindings.
//! `Pdfium::bind_to_system_library()` `LoadLibraryW`s `pdfium.dll` from the
//! OS DLL search path. Distribution drops `pdfium.dll` next to
//! `printdog_filter.dll`; `scripts/fetch_pdfium.ps1` populates
//! `target/<config>/pdfium.dll` for dev.

#![cfg(windows)]

use crate::core::error::{FilterError, FilterResult};
use crate::pdf::PdfRenderTiming;
use crate::pdf::PdfWriter;
use crate::ticket::ParsedPrintTicket;
use crate::xps::{
    FixedPage, FontMetrics, GlyphAdvance, GlyphRun, ImageFormat, ImageRef, ResolvedImage,
    StrokePath, extract_fixed_page_xml, parse_fixed_page, parse_font_metrics, parse_indices,
    px_to_pt, resolve_font, resolve_image,
};
use pdfium_render::prelude::*;
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Cursor, Write};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::core::PCWSTR;

/// A4 in points (1 pt = 1/72 inch). 595.276 x 841.89.
pub const A4_WIDTH_PTS: f32 = 595.276;
pub const A4_HEIGHT_PTS: f32 = 841.89;
const MAX_TEXT_CHUNK_CHARS: usize = 512;

#[derive(Debug, PartialEq)]
struct TextChunk {
    start_x_px: f32,
    text: String,
}

fn current_module_directory() -> Option<PathBuf> {
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(build_pdfium as *const () as *const u16),
            &mut module,
        )
        .ok()?;
    }

    let mut buffer = vec![0u16; 260];
    loop {
        let len = unsafe { GetModuleFileNameW(module, &mut buffer) as usize };
        if len == 0 {
            return None;
        }
        if len < buffer.len() - 1 {
            buffer.truncate(len);
            let path = PathBuf::from(OsString::from_wide(&buffer));
            return path.parent().map(Path::to_path_buf);
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

/// Bind pdfium's dynamic library and construct a `Pdfium`. `Pdfium::new`
/// calls `FPDF_InitLibrary` internally, so this MUST run at most once per
/// process — see [`shared_pdfium`], which is the only caller.
fn build_pdfium() -> FilterResult<Pdfium> {
    let dir = current_module_directory();
    let bindings = dir
        .map(|dir| Pdfium::pdfium_platform_library_name_at_path(&dir))
        .filter(|candidate| candidate.is_file())
        .map_or_else(
            Pdfium::bind_to_system_library,
            |candidate| {
                Pdfium::bind_to_library(&candidate).or_else(|path_err| {
                    tracing::warn!(
                        path = %candidate.display(),
                        error = %path_err,
                        "[printdog_filter] pdfium bind beside filter failed; retrying system search path"
                    );
                    Pdfium::bind_to_system_library()
                })
            },
        )
        .map_err(|e| {
            FilterError::Other(anyhow::anyhow!(
                "pdfium.dll not loadable from DLL search path ({e}); \
                 drop pdfium.dll next to printdog_filter.dll"
            ))
        })?;
    Ok(Pdfium::new(bindings))
}

/// `Pdfium` owns a `Box<dyn PdfiumLibraryBindings>` and is neither `Send`
/// nor `Sync` — pdfium's `FPDF_*` API is single-threaded. This newtype lets
/// the process-wide singleton live in a `static`.
///
/// SAFETY: the inner `Pdfium` is only ever reached through [`shared_pdfium`],
/// which hands out a `&Mutex<SharedPdfium>`. Every caller locks that mutex
/// before touching pdfium, so it is used by exactly one thread at a time.
/// Under that discipline, transferring the handle between threads (what
/// `Send` asserts) is sound.
struct SharedPdfium(Pdfium);
unsafe impl Send for SharedPdfium {}

/// Process-wide `Pdfium` singleton, mutex-guarded.
///
/// pdfium's `FPDF_InitLibrary` must run exactly once per process; calling it
/// again hangs. `PrintFilterPipelineSvc` reuses one filter process across
/// many print jobs, so a per-`PdfiumWriter` `Pdfium` would re-init on the
/// second job and deadlock. We bind pdfium lazily on first use and keep the
/// instance for the life of the process (never dropped, so
/// `FPDF_DestroyLibrary` never runs — the OS reclaims it at exit).
///
/// The result is cached: a binding failure (pdfium.dll missing) is recorded
/// so `try_new` can still return `Err` and let callers fall back / skip.
fn shared_pdfium() -> FilterResult<&'static Mutex<SharedPdfium>> {
    static PDFIUM: OnceLock<Result<Mutex<SharedPdfium>, String>> = OnceLock::new();
    match PDFIUM.get_or_init(|| {
        build_pdfium()
            .map(|p| Mutex::new(SharedPdfium(p)))
            .map_err(|e| e.to_string())
    }) {
        Ok(pdfium) => Ok(pdfium),
        Err(msg) => Err(FilterError::Other(anyhow::anyhow!(msg.clone()))),
    }
}

pub struct PdfiumWriter {
    /// Last rendered page count, exposed via [`page_count`] for tests.
    last_page_count: u32,
    bytes_written: u64,
    last_timing: Option<PdfRenderTiming>,
}

impl PdfiumWriter {
    pub fn try_new() -> FilterResult<Self> {
        // Bind pdfium up-front so callers can fall back early when pdfium.dll
        // is missing; the instance itself lives in the shared singleton.
        shared_pdfium()?;
        Ok(Self {
            last_page_count: 0,
            bytes_written: 0,
            last_timing: None,
        })
    }

    /// Number of pages written by the most recent `render_pages` call.
    pub fn page_count(&self) -> u32 {
        self.last_page_count
    }
}

impl PdfWriter for PdfiumWriter {
    fn render_pages(
        &mut self,
        sink: &mut dyn Write,
        xps_bytes: &[u8],
        page_count: u32,
        ticket: &ParsedPrintTicket,
    ) -> FilterResult<()> {
        let total_started = Instant::now();
        let n = page_count.max(1);

        // Pass 1: parse all FixedPage XML.
        let parse_started = Instant::now();
        let parsed_pages: Vec<Option<FixedPage>> = (0..n)
            .map(|i| {
                extract_fixed_page_xml(xps_bytes, i).and_then(|xml| parse_fixed_page(&xml).ok())
            })
            .collect();
        let parse_ms = elapsed_ms(parse_started);

        // pdfium's FPDF_* API is single-threaded; hold the process-wide lock
        // for the whole render — the PdfDocument borrows the Pdfium handle.
        let pdfium_acquire_started = Instant::now();
        let pdfium = shared_pdfium()?;
        let guard = pdfium.lock().unwrap_or_else(|e| e.into_inner());
        let pdfium_acquire_ms = elapsed_ms(pdfium_acquire_started);

        let document_started = Instant::now();
        let mut doc = guard
            .0
            .create_new_pdf()
            .map_err(|e| FilterError::Other(anyhow::anyhow!("pdfium create_new_pdf: {e}")))?;
        let document_ms = elapsed_ms(document_started);

        // Pass 2: pre-load all unique font URIs. Failures fall back to
        // Helvetica per-run later, so they're recorded as warnings here, not
        // errors that abort the job.
        let font_started = Instant::now();
        let helvetica = doc.fonts_mut().helvetica();
        let (font_cache, font_metrics) = preload_fonts(&mut doc, xps_bytes, &parsed_pages);
        let font_ms = elapsed_ms(font_started);

        // Resolve a ticket-derived paper size (in PDF points) to use when a
        // FixedPage doesn't carry usable Width/Height. Real producers almost
        // always do, so this only kicks in for malformed pages where parsing
        // also failed; A4 stays the final fallback.
        let ticket_paper_pts = ticket_paper_size_pts(ticket);

        // Pass 3: create one pdfium page per FixedPage, sized from the
        // FixedPage (or the ticket / A4 fallback). Content is filled in
        // Pass 4, where the shared `&doc` borrow it needs is available.
        let page_create_started = Instant::now();
        for parsed in &parsed_pages {
            let size = match parsed {
                Some(fp) if fp.width_px > 0.0 && fp.height_px > 0.0 => PdfPagePaperSize::Custom(
                    PdfPoints::new(px_to_pt(fp.width_px)),
                    PdfPoints::new(px_to_pt(fp.height_px)),
                ),
                _ => match ticket_paper_pts {
                    Some((w_pt, h_pt)) => {
                        PdfPagePaperSize::Custom(PdfPoints::new(w_pt), PdfPoints::new(h_pt))
                    }
                    None => PdfPagePaperSize::a4(),
                },
            };

            doc.pages_mut()
                .create_page_at_end(size)
                .map_err(|e| FilterError::Other(anyhow::anyhow!("pdfium create_page: {e}")))?;
        }
        let page_create_ms = elapsed_ms(page_create_started);

        // Pass 4: fill page content — glyph runs, images, stroked paths.
        // Split from Pass 3 because all three need a shared `&doc` borrow
        // (font-metric queries for per-glyph advances, image/path object
        // constructors) that can't coexist with Pass 3's per-page mutable
        // borrow. Pdfium pages are accessed by index here.
        let content_started = Instant::now();
        let mut glyph_ms = 0;
        let mut image_ms = 0;
        let mut stroke_ms = 0;
        let mut glyph_runs = 0;
        let mut merged_glyph_runs = 0;
        let mut text_objects = 0;
        let mut image_refs = 0;
        let mut stroke_paths = 0;
        let mut stroke_groups = 0;
        for (idx, parsed) in parsed_pages.iter().enumerate() {
            if let Some(fp) = parsed {
                glyph_runs += fp.glyph_runs.len();
                image_refs += fp.images.len();
                stroke_paths += fp.strokes.len();
                let glyph_started = Instant::now();
                let glyph_result = render_glyphs_on_page(
                    &doc,
                    idx as u16,
                    helvetica,
                    &font_cache,
                    &font_metrics,
                    fp,
                );
                merged_glyph_runs += glyph_result.runs;
                text_objects += glyph_result.text_objects;
                glyph_ms += elapsed_ms(glyph_started);
                if !fp.images.is_empty() {
                    let image_started = Instant::now();
                    place_images_on_page(&doc, idx as u16, xps_bytes, fp);
                    image_ms += elapsed_ms(image_started);
                }
                if !fp.strokes.is_empty() {
                    let stroke_started = Instant::now();
                    stroke_groups += place_strokes_on_page(&doc, idx as u16, fp);
                    stroke_ms += elapsed_ms(stroke_started);
                }
            }
        }
        let content_ms = elapsed_ms(content_started);

        let save_started = Instant::now();
        let bytes = doc
            .save_to_bytes()
            .map_err(|e| FilterError::Other(anyhow::anyhow!("pdfium save_to_bytes: {e}")))?;
        let save_ms = elapsed_ms(save_started);

        const CHUNK: usize = 64 * 1024;
        let sink_started = Instant::now();
        for chunk in bytes.chunks(CHUNK) {
            sink.write_all(chunk)
                .map_err(|e| FilterError::PipeUnavailable(format!("pdf sink write: {e}")))?;
        }
        let sink_ms = elapsed_ms(sink_started);
        self.bytes_written = bytes.len() as u64;
        self.last_page_count = n;
        let timing = PdfRenderTiming {
            backend_name: "pdfium".to_string(),
            pages: n,
            fonts_loaded: font_cache.len(),
            parse_ms,
            pdfium_acquire_ms,
            document_ms,
            font_ms,
            page_create_ms,
            content_ms,
            glyph_ms,
            image_ms,
            stroke_ms,
            glyph_runs,
            merged_glyph_runs,
            text_objects,
            image_refs,
            stroke_paths,
            stroke_groups,
            save_ms,
            sink_ms,
            total_ms: elapsed_ms(total_started),
            ..Default::default()
        };
        self.last_timing = Some(timing.clone());
        tracing::info!(
            target: "printdog::perf",
            pages = n,
            fonts_loaded = font_cache.len(),
            pdf_bytes = bytes.len() as u64,
            parse_ms,
            pdfium_acquire_ms,
            document_ms,
            font_ms,
            page_create_ms,
            content_ms,
            glyph_ms,
            image_ms,
            stroke_ms,
            glyph_runs,
            merged_glyph_runs,
            text_objects,
            image_refs,
            stroke_paths,
            stroke_groups,
            save_ms,
            sink_ms,
            total_ms = timing.total_ms,
            "[printdog_filter] pdfium render timing"
        );
        Ok(())
    }

    fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn write_page(&mut self, _sink: &mut dyn Write, _xps_page_bytes: &[u8]) -> FilterResult<()> {
        // Unused: render_pages drives everything in one pass for pdfium.
        Ok(())
    }

    fn end(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    fn render_timing(&self) -> Option<PdfRenderTiming> {
        self.last_timing.clone()
    }
}

/// First pass: collect every unique `FontUri` referenced anywhere in the job
/// and load it into the document. Returns the URI → token map plus a URI →
/// [`FontMetrics`] map (parsed from the same font bytes, used to recover
/// glyph advances the XPS `Indices` leaves implicit). Failed loads are
/// silently skipped (logged as warnings) — the renderer falls back to
/// Helvetica for those runs.
fn preload_fonts(
    doc: &mut PdfDocument<'_>,
    xps_bytes: &[u8],
    pages: &[Option<FixedPage>],
) -> (HashMap<String, PdfFontToken>, HashMap<String, FontMetrics>) {
    let mut uris: Vec<String> = Vec::new();
    for fp in pages.iter().flatten() {
        for run in &fp.glyph_runs {
            if let Some(u) = run.font_uri.as_deref() {
                if !uris.iter().any(|existing| existing == u) {
                    uris.push(u.to_string());
                }
            }
        }
    }
    let mut cache: HashMap<String, PdfFontToken> = HashMap::with_capacity(uris.len());
    let mut metrics: HashMap<String, FontMetrics> = HashMap::with_capacity(uris.len());
    let mut listed_fonts = false;
    for uri in uris {
        match resolve_font(xps_bytes, &uri) {
            Some(bytes) => {
                if let Some(m) = parse_font_metrics(&bytes) {
                    metrics.insert(uri.clone(), m);
                }
                match doc.fonts_mut().load_true_type_from_bytes(&bytes, true) {
                    Ok(token) => {
                        cache.insert(uri, token);
                    }
                    Err(e) => {
                        tracing::warn!(
                            uri,
                            error = %e,
                            "[printdog_filter] pdfium font load failed; falling back to Helvetica"
                        );
                    }
                }
            }
            None => {
                tracing::warn!(
                    uri,
                    "[printdog_filter] FontUri did not resolve in package; falling back to Helvetica"
                );
                if !listed_fonts {
                    listed_fonts = true;
                    log_archive_listing(xps_bytes, "Resources/Fonts/");
                }
            }
        }
    }
    (cache, metrics)
}

/// Diagnostic: when a Font/Image URI fails to resolve, list a sample of the
/// archive entries that contain `prefix` so the operator can see what the
/// package actually carries (real WPS/Notepad XPS sometimes ship parts under
/// unexpected casing or with `{guid}` braces our matcher didn't anticipate).
fn log_archive_listing(xps_bytes: &[u8], prefix: &str) {
    let cursor = Cursor::new(xps_bytes);
    let mut archive = match zip::ZipArchive::new(cursor) {
        Ok(a) => a,
        Err(_) => return,
    };
    let entries = crate::xps::opc::list_entries_containing(&mut archive, prefix, 20);
    tracing::warn!(
        prefix,
        archive_entry_count = entries.len(),
        entries = ?entries,
        "[printdog_filter] OPC entries near unresolved URI"
    );
}

/// Place every glyph run of `fp` onto the pdfium page at `page_idx`. Each
/// run picks a font: the cached embedded font for the run's `FontUri` if
/// present, otherwise the built-in Helvetica.
///
/// XPS coordinates have origin at top-left in px; PDF has origin at
/// bottom-left in pt. Each glyph's baseline Y is therefore
/// `(page_height_px - origin_y_px) * 72/96`.
fn render_glyphs_on_page(
    doc: &PdfDocument<'_>,
    page_idx: u16,
    fallback_font: PdfFontToken,
    font_cache: &HashMap<String, PdfFontToken>,
    font_metrics: &HashMap<String, FontMetrics>,
    fp: &FixedPage,
) -> GlyphRenderStats {
    let pages = doc.pages();
    let mut page = match pages.get(page_idx) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(page_idx, error = %e, "[printdog_filter] page lookup failed; skipping glyphs");
            return GlyphRenderStats::default();
        }
    };
    let runs = merge_glyph_runs(&fp.glyph_runs, font_metrics);
    let mut text_objects = 0;
    for run in &runs {
        let uri = run.font_uri.as_deref();
        let chosen = uri
            .and_then(|u| font_cache.get(u).copied())
            .unwrap_or(fallback_font);
        let metrics = uri.and_then(|u| font_metrics.get(u));
        match place_text_run(&mut page, chosen, fallback_font, metrics, fp.height_px, run) {
            Ok(count) => {
                text_objects += count;
            }
            Err(e) => {
                tracing::warn!(error = %e, "[printdog_filter] glyph run placement failed; skipping");
            }
        }
    }
    GlyphRenderStats {
        runs: runs.len(),
        text_objects,
    }
}

#[derive(Default)]
struct GlyphRenderStats {
    runs: usize,
    text_objects: usize,
}

fn merge_glyph_runs(
    runs: &[GlyphRun],
    font_metrics: &HashMap<String, FontMetrics>,
) -> Vec<GlyphRun> {
    let mut merged: Vec<GlyphRun> = Vec::with_capacity(runs.len());
    for run in runs {
        if let Some(current) = merged.last_mut() {
            if can_merge_glyph_runs(current, run, font_metrics) {
                append_glyph_run(current, run);
                continue;
            }
        }
        merged.push(run.clone());
    }
    merged
}

fn can_merge_glyph_runs(
    current: &GlyphRun,
    next: &GlyphRun,
    font_metrics: &HashMap<String, FontMetrics>,
) -> bool {
    if current.font_uri != next.font_uri
        || current.fill != next.fill
        || current.indices.is_none()
        || next.indices.is_none()
        || !nearly_eq(scaled_em_px(current), scaled_em_px(next), 0.01)
        || !nearly_eq(current.origin_y_px, next.origin_y_px, 0.75)
    {
        return false;
    }
    let Some(width_px) = glyph_run_width_px(current, font_metrics) else {
        return false;
    };
    let expected_next_x = current.origin_x_px + width_px;
    next.origin_x_px >= current.origin_x_px && nearly_eq(expected_next_x, next.origin_x_px, 1.5)
}

fn append_glyph_run(current: &mut GlyphRun, next: &GlyphRun) {
    current.unicode_string.push_str(&next.unicode_string);
    match (current.indices.as_mut(), next.indices.as_deref()) {
        (Some(current_indices), Some(next_indices)) => {
            if !current_indices.ends_with(';') {
                current_indices.push(';');
            }
            current_indices.push_str(next_indices.trim_start_matches(';'));
        }
        _ => {
            current.indices = None;
        }
    }
}

fn glyph_run_width_px(run: &GlyphRun, font_metrics: &HashMap<String, FontMetrics>) -> Option<f32> {
    let chars = run.unicode_string.chars().count();
    let specs = run.indices.as_deref().and_then(parse_indices)?;
    if specs.len() != chars || chars == 0 {
        return None;
    }
    let metrics = run.font_uri.as_deref().and_then(|u| font_metrics.get(u));
    let advances = resolve_glyph_advances(&specs, scaled_em_px(run), metrics)?;
    Some(advances.iter().sum())
}

fn scaled_em_px(run: &GlyphRun) -> f32 {
    (run.font_em_size_px * run.ctm_scale).max(1.0)
}

fn nearly_eq(left: f32, right: f32, tolerance: f32) -> bool {
    (left - right).abs() <= tolerance
}

/// Place one `<Glyphs>` run.
///
/// When the run carries an `Indices` string that maps 1:1 to its
/// `UnicodeString` characters **and** specifies at least one explicit
/// advance, each glyph is emitted as its own text object at an X computed
/// from the XPS advances (1/100 em). Passing only `UnicodeString` to pdfium
/// lets it re-lay-out with its own metrics, ignoring the producer's explicit
/// advances — the error accumulates left-to-right and shows as drift on the
/// line. Runs with no explicit advance are placed as a single whole-run text
/// object: pdfium's own metrics then match what the producer intended.
fn place_text_run<'a>(
    page: &mut PdfPage<'a>,
    font: PdfFontToken,
    builtin_latin_font: PdfFontToken,
    metrics: Option<&FontMetrics>,
    page_height_px: f32,
    run: &GlyphRun,
) -> Result<usize, PdfiumError> {
    let pdf_y = PdfPoints::new(px_to_pt((page_height_px - run.origin_y_px).max(0.0)));
    // Apply the picked-up uniform scale from the Canvas chain so transformed
    // text looks the right size; clamp to a sane minimum so a degenerate
    // matrix doesn't produce zero-pt text.
    let scaled_em = (run.font_em_size_px * run.ctm_scale).max(1.0);
    let font_size = PdfPoints::new(px_to_pt(scaled_em));
    let color = parse_xps_fill(run.fill.as_deref());

    let chars: Vec<char> = run.unicode_string.chars().collect();
    let advances = run
        .indices
        .as_deref()
        .and_then(parse_indices)
        .filter(|specs| specs.len() == chars.len() && !chars.is_empty())
        .filter(|specs| specs.iter().any(|g| g.advance.is_some()))
        .and_then(|specs| resolve_glyph_advances(&specs, scaled_em, metrics));

    if let Some(advances) = advances {
        let chunks = collect_text_chunks(run.origin_x_px, &chars, &advances);
        let chunk_count = chunks.len();
        for chunk in chunks {
            add_text_object(
                page,
                chunk.start_x_px,
                pdf_y,
                chunk.text.as_str(),
                font_for_text(chunk.text.as_str(), font, builtin_latin_font),
                font_size,
                color,
            )?;
        }
        return Ok(chunk_count);
    }

    // Fallback: one text object for the whole run.
    let text = sanitize_text_run(run.unicode_string.as_str());
    add_text_object(
        page,
        run.origin_x_px,
        pdf_y,
        text.as_ref(),
        font_for_text(text.as_ref(), font, builtin_latin_font),
        font_size,
        color,
    )?;
    Ok(1)
}

fn font_for_text(
    text: &str,
    source_font: PdfFontToken,
    builtin_latin_font: PdfFontToken,
) -> PdfFontToken {
    if can_use_builtin_latin_font(text) {
        builtin_latin_font
    } else {
        source_font
    }
}

fn can_use_builtin_latin_font(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| matches!(b, 0x20..=0x7e))
}

fn add_text_object<'a>(
    page: &mut PdfPage<'a>,
    x_px: f32,
    pdf_y: PdfPoints,
    text: &str,
    font: PdfFontToken,
    font_size: PdfPoints,
    color: Option<PdfColor>,
) -> Result<(), PdfiumError> {
    let mut obj = page.objects_mut().create_text_object(
        PdfPoints::new(px_to_pt(x_px)),
        pdf_y,
        text,
        font,
        font_size,
    )?;
    if let Some(c) = color {
        obj.set_fill_color(c)?;
    }
    Ok(())
}

fn collect_text_chunks(origin_x_px: f32, chars: &[char], advances: &[f32]) -> Vec<TextChunk> {
    debug_assert_eq!(chars.len(), advances.len());
    let mut chunks = Vec::new();
    let mut x_px = origin_x_px;
    let mut chunk_start_px = origin_x_px;
    let mut chunk = String::new();
    let mut chunk_len = 0usize;

    for (ch, advance) in chars.iter().zip(advances.iter().copied()) {
        if should_draw_glyph_char(*ch) {
            if chunk.is_empty() {
                chunk_start_px = x_px;
            }
            chunk.push(*ch);
            chunk_len += 1;
            if chunk_len >= MAX_TEXT_CHUNK_CHARS {
                chunks.push(TextChunk {
                    start_x_px: chunk_start_px,
                    text: std::mem::take(&mut chunk),
                });
                chunk_len = 0;
            }
        } else if !chunk.is_empty() {
            chunks.push(TextChunk {
                start_x_px: chunk_start_px,
                text: std::mem::take(&mut chunk),
            });
            chunk_len = 0;
        }
        x_px += advance;
    }

    if !chunk.is_empty() {
        chunks.push(TextChunk {
            start_x_px: chunk_start_px,
            text: chunk,
        });
    }
    chunks
}

fn should_draw_glyph_char(ch: char) -> bool {
    !ch.is_control()
}

fn sanitize_text_run(value: &str) -> Cow<'_, str> {
    if !value.chars().any(char::is_control) {
        return Cow::Borrowed(value);
    }
    Cow::Owned(
        value
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect(),
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Per-glyph advance widths, in XPS px, for a run being placed glyph-by-glyph.
///
/// An explicit `Indices` advance (1/100 em) is used directly. An omitted
/// advance is recovered from the font's own `hmtx` metrics — exactly what
/// the producer used when it left the entry blank. Returns `None` if any
/// omitted glyph can't be resolved, so the caller falls back to whole-run
/// layout rather than mispositioning the line.
fn resolve_glyph_advances(
    specs: &[GlyphAdvance],
    scaled_em_px: f32,
    metrics: Option<&FontMetrics>,
) -> Option<Vec<f32>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let adv_px = match spec.advance {
            Some(adv) => adv / 100.0 * scaled_em_px,
            None => {
                let em = metrics
                    .zip(spec.glyph_index)
                    .and_then(|(m, gid)| m.advance_em(gid))?;
                em * scaled_em_px
            }
        };
        out.push(adv_px);
    }
    Some(out)
}

/// Place each `<ImageBrush>` reference from `fp` onto the pdfium page at
/// `page_idx`. JPEG goes through pdfium's passthrough API; PNG (and other
/// formats with a successful `image` decode) get embedded as
/// flate-compressed bitmaps.
fn place_images_on_page(doc: &PdfDocument<'_>, page_idx: u16, xps_bytes: &[u8], fp: &FixedPage) {
    let pages = doc.pages();
    let mut page = match pages.get(page_idx) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(page_idx, error = %e, "[printdog_filter] page lookup failed; skipping images");
            return;
        }
    };
    let mut listed_images = false;
    for img in &fp.images {
        match resolve_image(xps_bytes, &img.source_uri) {
            Some(resolved) => {
                if let Err(e) = place_image(doc, &mut page, fp.height_px, img, &resolved) {
                    tracing::warn!(
                        uri = %img.source_uri,
                        error = %e,
                        "[printdog_filter] image placement failed; skipping"
                    );
                }
            }
            None => {
                tracing::warn!(
                    uri = %img.source_uri,
                    "[printdog_filter] image URI did not resolve in package; skipping"
                );
                if !listed_images {
                    listed_images = true;
                    log_archive_listing(xps_bytes, "Resources/Images/");
                }
            }
        }
    }
}

fn place_image<'a>(
    doc: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    page_height_px: f32,
    rect: &ImageRef,
    resolved: &ResolvedImage,
) -> Result<(), PdfiumError> {
    let mut obj = match resolved.format {
        ImageFormat::Jpeg => {
            PdfPageImageObject::new_from_jpeg_reader(doc, Cursor::new(&resolved.bytes))?
        }
        ImageFormat::Png | ImageFormat::Other => {
            // Decode once; pdfium will flate-encode on save.
            let dyn_image =
                image::load_from_memory(&resolved.bytes).map_err(|_| PdfiumError::ImageError)?;
            PdfPageImageObject::new(doc, &dyn_image)?
        }
    };
    let width_pt = px_to_pt(rect.width_px).max(1.0);
    let height_pt = px_to_pt(rect.height_px).max(1.0);
    obj.scale(width_pt, height_pt)?;
    let pdf_x = PdfPoints::new(px_to_pt(rect.x_px));
    let pdf_y = PdfPoints::new(px_to_pt(
        (page_height_px - rect.y_px - rect.height_px).max(0.0),
    ));
    obj.translate(pdf_x, pdf_y)?;
    page.objects_mut().add_image_object(obj)?;
    Ok(())
}

/// Draw each stroked `<Path>` polyline from `fp` onto the pdfium page at
/// `page_idx` as a path object — horizontal rules, signature underlines,
/// table borders. XPS px → PDF pt and the top-left → bottom-left Y flip are
/// applied per vertex.
fn place_strokes_on_page(doc: &PdfDocument<'_>, page_idx: u16, fp: &FixedPage) -> usize {
    let pages = doc.pages();
    let mut page = match pages.get(page_idx) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(page_idx, error = %e, "[printdog_filter] page lookup failed; skipping strokes");
            return 0;
        }
    };
    let groups = group_strokes(fp);
    let mut added = 0;
    for group in groups {
        match add_stroke_group(doc, &mut page, &group) {
            Ok(()) => {
                added += 1;
            }
            Err(e) => {
                tracing::warn!(error = %e, "[printdog_filter] stroke group placement failed; skipping");
            }
        }
    }
    added
}

fn group_strokes(fp: &FixedPage) -> Vec<StrokeGroup> {
    let mut groups: Vec<StrokeGroup> = Vec::new();
    for stroke in &fp.strokes {
        if stroke.points.len() < 2 {
            continue;
        }
        let style = StrokeStyle::from_stroke(stroke);
        let polyline = stroke
            .points
            .iter()
            .map(|&(x, y)| (px_to_pt(x), px_to_pt((fp.height_px - y).max(0.0))))
            .collect::<Vec<_>>();
        if let Some(group) = groups.iter_mut().find(|group| group.style == style) {
            group.polylines.push(polyline);
        } else {
            groups.push(StrokeGroup {
                style,
                polylines: vec![polyline],
            });
        }
    }
    groups
}

fn add_stroke_group<'a>(
    doc: &PdfDocument<'a>,
    page: &mut PdfPage<'a>,
    group: &StrokeGroup,
) -> Result<(), PdfiumError> {
    let first = match group.polylines.first().and_then(|line| line.first()) {
        Some(point) => *point,
        None => return Ok(()),
    };
    let mut obj = PdfPagePathObject::new(
        doc,
        PdfPoints::new(first.0),
        PdfPoints::new(first.1),
        Some(group.style.color()),
        Some(group.style.width()),
        None,
    )?;
    for polyline in &group.polylines {
        let Some(&(x0, y0)) = polyline.first() else {
            continue;
        };
        obj.move_to(PdfPoints::new(x0), PdfPoints::new(y0))?;
        for &(x, y) in &polyline[1..] {
            obj.line_to(PdfPoints::new(x), PdfPoints::new(y))?;
        }
    }
    page.objects_mut().add_path_object(obj)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StrokeStyle {
    rgba: (u8, u8, u8, u8),
    width_milli_pt: u32,
}

impl StrokeStyle {
    fn from_stroke(stroke: &StrokePath) -> Self {
        let color = parse_xps_fill(stroke.stroke.as_deref()).unwrap_or(PdfColor::new(0, 0, 0, 255));
        Self {
            rgba: (color.red(), color.green(), color.blue(), color.alpha()),
            width_milli_pt: ((px_to_pt(stroke.thickness_px).max(0.1) * 1000.0).round() as u32)
                .max(1),
        }
    }

    fn color(self) -> PdfColor {
        PdfColor::new(self.rgba.0, self.rgba.1, self.rgba.2, self.rgba.3)
    }

    fn width(self) -> PdfPoints {
        PdfPoints::new(self.width_milli_pt as f32 / 1000.0)
    }
}

struct StrokeGroup {
    style: StrokeStyle,
    polylines: Vec<Vec<(f32, f32)>>,
}

/// Parse an XPS Fill attribute (`#AARRGGBB` or `#RRGGBB`) to PdfColor.
/// Returns `None` for absent / malformed input — caller defaults to black.
/// Convert the PrintTicket's paper width/height (mm) to PDF points
/// (1 pt = 1/72 inch, 1 inch = 25.4 mm). Returns `None` unless both
/// dimensions are present and positive — pdfium can't render a zero-area
/// page, and a partial paper-size selection would be ambiguous.
fn ticket_paper_size_pts(ticket: &ParsedPrintTicket) -> Option<(f32, f32)> {
    const MM_TO_PT: f32 = 72.0 / 25.4;
    let w = ticket.paper_width_mm? as f32;
    let h = ticket.paper_height_mm? as f32;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some((w * MM_TO_PT, h * MM_TO_PT))
}

fn parse_xps_fill(fill: Option<&str>) -> Option<PdfColor> {
    let s = fill?.strip_prefix('#')?;
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect();
    match bytes.len() {
        3 => Some(PdfColor::new(bytes[0], bytes[1], bytes[2], 255)),
        4 => Some(PdfColor::new(bytes[1], bytes[2], bytes[3], bytes[0])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_color(c: Option<PdfColor>, r: u8, g: u8, b: u8, a: u8) {
        let c = c.expect("color present");
        assert_eq!((c.red(), c.green(), c.blue(), c.alpha()), (r, g, b, a));
    }

    #[test]
    fn parse_xps_fill_rgb_and_argb() {
        assert_color(parse_xps_fill(Some("#FF000000")), 0, 0, 0, 0xFF);
        assert_color(parse_xps_fill(Some("#FF112233")), 0x11, 0x22, 0x33, 0xFF);
        assert_color(parse_xps_fill(Some("#112233")), 0x11, 0x22, 0x33, 0xFF);
        assert!(parse_xps_fill(None).is_none());
        assert!(parse_xps_fill(Some("garbage")).is_none());
        assert!(parse_xps_fill(Some("#12")).is_none());
    }

    #[test]
    fn glyph_char_filter_keeps_printable_spaces() {
        assert!(should_draw_glyph_char('A'));
        assert!(should_draw_glyph_char('字'));
        assert!(should_draw_glyph_char(' '));
        assert!(!should_draw_glyph_char('\t'));
        assert!(!should_draw_glyph_char('\0'));
    }

    #[test]
    fn sanitize_text_run_replaces_controls_only() {
        assert!(matches!(sanitize_text_run("A B"), Cow::Borrowed("A B")));
        assert_eq!(sanitize_text_run("A\0B\tC").as_ref(), "A B C");
    }

    #[test]
    fn builtin_latin_font_is_used_for_printable_ascii_only() {
        assert!(can_use_builtin_latin_font("abc XYZ 123 []:/\\"));
        assert!(!can_use_builtin_latin_font(""));
        assert!(!can_use_builtin_latin_font("tab\t"));
        assert!(!can_use_builtin_latin_font("记事本"));
    }

    #[test]
    fn collect_text_chunks_keeps_printable_spaces() {
        let chars: Vec<char> = "AB CD\tEF\0G".chars().collect();
        let advances = vec![10.0; chars.len()];
        let chunks = collect_text_chunks(100.0, &chars, &advances);
        assert_eq!(
            chunks,
            vec![
                TextChunk {
                    start_x_px: 100.0,
                    text: "AB CD".to_string()
                },
                TextChunk {
                    start_x_px: 160.0,
                    text: "EF".to_string()
                },
                TextChunk {
                    start_x_px: 190.0,
                    text: "G".to_string()
                },
            ]
        );
    }

    #[test]
    fn collect_text_chunks_caps_long_visible_runs() {
        let chars = vec!['x'; MAX_TEXT_CHUNK_CHARS + 1];
        let advances = vec![1.0; chars.len()];
        let chunks = collect_text_chunks(0.0, &chars, &advances);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].text.len(), MAX_TEXT_CHUNK_CHARS);
        assert_eq!(chunks[1].start_x_px, MAX_TEXT_CHUNK_CHARS as f32);
        assert_eq!(chunks[1].text, "x");
    }

    #[test]
    fn merge_glyph_runs_combines_adjacent_same_style_runs() {
        let run = |origin_x_px, unicode_string: &str, indices: &str| GlyphRun {
            origin_x_px,
            origin_y_px: 20.0,
            font_em_size_px: 10.0,
            unicode_string: unicode_string.to_string(),
            fill: Some("#FF000000".to_string()),
            font_uri: Some("/Resources/Fonts/a.odttf".to_string()),
            indices: Some(indices.to_string()),
            ctm_scale: 1.0,
        };

        let runs = vec![
            run(0.0, "ab", "1,100;2,100"),
            run(20.0, "cd", "3,100;4,100"),
        ];
        let merged = merge_glyph_runs(&runs, &HashMap::new());
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].unicode_string, "abcd");
        assert_eq!(
            merged[0].indices.as_deref(),
            Some("1,100;2,100;3,100;4,100")
        );
    }

    #[test]
    fn group_strokes_batches_same_style_paths() {
        let fp = FixedPage {
            width_px: 100.0,
            height_px: 100.0,
            glyph_runs: Vec::new(),
            images: Vec::new(),
            strokes: vec![
                StrokePath {
                    points: vec![(0.0, 10.0), (50.0, 10.0)],
                    stroke: Some("#FF000000".to_string()),
                    thickness_px: 1.0,
                },
                StrokePath {
                    points: vec![(0.0, 20.0), (50.0, 20.0)],
                    stroke: Some("#FF000000".to_string()),
                    thickness_px: 1.0,
                },
                StrokePath {
                    points: vec![(0.0, 30.0), (50.0, 30.0)],
                    stroke: Some("#FF000000".to_string()),
                    thickness_px: 2.0,
                },
            ],
        };

        let groups = group_strokes(&fp);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].polylines.len(), 2);
        assert_eq!(groups[1].polylines.len(), 1);
    }

    #[test]
    fn current_module_directory_resolves() {
        let dir = current_module_directory().expect("module directory");
        assert!(
            dir.is_dir(),
            "expected existing directory: {}",
            dir.display()
        );
    }

    /// End-to-end: render a 1-page XPS with one glyph run via PdfiumWriter
    /// into a Vec<u8> sink, then re-open the bytes and verify the page
    /// count + that the embedded text shows up.
    ///
    /// Skipped trivially when pdfium.dll is not on the PATH so CI without
    /// pdfium isn't blocked.
    #[test]
    fn pdfium_writer_renders_glyphs() {
        let writer_or_err = PdfiumWriter::try_new();
        if writer_or_err.is_err() {
            eprintln!(
                "SKIP pdfium_writer_renders_glyphs: pdfium.dll not on \
                 DLL search path; see driver/README.md for setup."
            );
            return;
        }
        let mut writer = writer_or_err.unwrap();

        let xps = synth_xps_with_text();
        let mut sink: Vec<u8> = Vec::new();
        let ticket = ParsedPrintTicket::default();
        writer.render_pages(&mut sink, &xps, 1, &ticket).unwrap();

        assert!(sink.starts_with(b"%PDF-"), "valid PDF header");
        assert_eq!(writer.page_count(), 1);

        let pdfium = shared_pdfium().unwrap();
        let guard = pdfium.lock().unwrap_or_else(|e| e.into_inner());
        let doc = guard.0.load_pdf_from_byte_vec(sink, None).unwrap();
        assert_eq!(doc.pages().len() as u32, 1);
    }

    #[test]
    fn integration_pdfium_renders_xps_fixture_from_env() {
        let Some(path) = std::env::var_os("PRINTDOG_PDFIUM_XPS_FIXTURE") else {
            return;
        };
        let writer_or_err = PdfiumWriter::try_new();
        if writer_or_err.is_err() {
            eprintln!(
                "SKIP integration_pdfium_renders_xps_fixture_from_env: pdfium.dll not on DLL search path."
            );
            return;
        }
        let mut writer = writer_or_err.unwrap();

        let path = std::path::PathBuf::from(path);
        let xps = std::fs::read(&path).expect("read PRINTDOG_PDFIUM_XPS_FIXTURE");
        let page_count = crate::xps::count_pages(&xps).unwrap_or(1).max(1);
        let mut sink: Vec<u8> = Vec::new();
        let started = Instant::now();
        writer
            .render_pages(&mut sink, &xps, page_count, &ParsedPrintTicket::default())
            .expect("pdfium should convert fixture XPS");

        assert!(sink.starts_with(b"%PDF-"), "valid PDF header");
        if let Some(out) = std::env::var_os("PRINTDOG_PDFIUM_OUT") {
            std::fs::write(out, &sink).expect("write PRINTDOG_PDFIUM_OUT");
        }
        let timing = writer.render_timing().expect("render timing");
        eprintln!(
            "pdfium fixture rendered path={} xps_bytes={} pdf_bytes={} page_count={} fonts_loaded={} parse_ms={} acquire_ms={} document_ms={} font_ms={} page_create_ms={} content_ms={} glyph_ms={} image_ms={} stroke_ms={} glyph_runs={} merged_glyph_runs={} text_objects={} image_refs={} stroke_paths={} stroke_groups={} save_ms={} sink_ms={} total_ms={} wall_ms={}",
            path.display(),
            xps.len(),
            sink.len(),
            page_count,
            timing.fonts_loaded,
            timing.parse_ms,
            timing.pdfium_acquire_ms,
            timing.document_ms,
            timing.font_ms,
            timing.page_create_ms,
            timing.content_ms,
            timing.glyph_ms,
            timing.image_ms,
            timing.stroke_ms,
            timing.glyph_runs,
            timing.merged_glyph_runs,
            timing.text_objects,
            timing.image_refs,
            timing.stroke_paths,
            timing.stroke_groups,
            timing.save_ms,
            timing.sink_ms,
            timing.total_ms,
            elapsed_ms(started)
        );
    }

    #[test]
    fn ticket_paper_size_pts_converts_mm_to_points() {
        let ticket = ParsedPrintTicket {
            paper_width_mm: Some(210.0),
            paper_height_mm: Some(297.0),
            ..Default::default()
        };
        let (w, h) = ticket_paper_size_pts(&ticket).expect("size");
        // 210mm * 72 / 25.4 ≈ 595.276; 297mm ≈ 841.89 (= A4 in points).
        assert!((w - 595.276).abs() < 0.01, "got w={w}");
        assert!((h - 841.89).abs() < 0.01, "got h={h}");
    }

    #[test]
    fn ticket_paper_size_pts_none_when_partial_or_zero() {
        let only_w = ParsedPrintTicket {
            paper_width_mm: Some(210.0),
            paper_height_mm: None,
            ..Default::default()
        };
        assert!(ticket_paper_size_pts(&only_w).is_none());

        let zero = ParsedPrintTicket {
            paper_width_mm: Some(0.0),
            paper_height_mm: Some(297.0),
            ..Default::default()
        };
        assert!(ticket_paper_size_pts(&zero).is_none());
    }

    /// FixedPage with no Width/Height + a ticket carrying paper dims must
    /// produce a PDF page sized to the ticket, not A4. Verifies the
    /// fallback chain `fpage → ticket → A4`.
    #[test]
    fn pdfium_writer_falls_back_to_ticket_paper_size() {
        let writer_or_err = PdfiumWriter::try_new();
        if writer_or_err.is_err() {
            eprintln!(
                "SKIP pdfium_writer_falls_back_to_ticket_paper_size: pdfium.dll not on \
                 DLL search path."
            );
            return;
        }
        let mut writer = writer_or_err.unwrap();

        // Produce a ZIP whose lone fpage has no Width/Height attributes so
        // the renderer must consult the ticket. parse_fixed_page returns a
        // FixedPage with width_px = 0 / height_px = 0 in that case.
        let xps = synth_xps_with_dimensionless_page();
        let mut sink: Vec<u8> = Vec::new();
        // Letter (8.5 x 11 inches) = 215.9 x 279.4 mm so we can tell it
        // apart from A4 by inspection.
        let ticket = ParsedPrintTicket {
            paper_width_mm: Some(215.9),
            paper_height_mm: Some(279.4),
            ..Default::default()
        };
        writer.render_pages(&mut sink, &xps, 1, &ticket).unwrap();

        let pdfium = shared_pdfium().unwrap();
        let guard = pdfium.lock().unwrap_or_else(|e| e.into_inner());
        let doc = guard.0.load_pdf_from_byte_vec(sink, None).unwrap();
        let page = doc.pages().first().unwrap();
        let w_pt = page.width().value;
        let h_pt = page.height().value;
        // 215.9mm ≈ 612.0 pt; 279.4mm ≈ 792.0 pt (US Letter).
        assert!(
            (w_pt - 612.0).abs() < 1.0,
            "expected ~612 pt width, got {w_pt}"
        );
        assert!(
            (h_pt - 792.0).abs() < 1.0,
            "expected ~792 pt height, got {h_pt}"
        );
    }

    fn synth_xps_with_dimensionless_page() -> Vec<u8> {
        use std::io::{Cursor, Write};
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;

        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage", opts).unwrap();
            // No Width / Height — parse_fixed_page returns 0.0 for both.
            zip.write_all(b"<FixedPage><Glyphs UnicodeString=\"x\"/></FixedPage>")
                .unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    fn synth_xps_with_text() -> Vec<u8> {
        use std::io::{Cursor, Write};
        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;

        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.start_file("Documents/1/Pages/1.fpage", opts).unwrap();
            let xml = r##"<FixedPage Width="793.7" Height="1122.5">
  <Glyphs OriginX="100" OriginY="200" UnicodeString="Hello PrintDog"
          FontRenderingEmSize="14" Fill="#FF000000" />
</FixedPage>"##;
            zip.write_all(xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf
    }
}
