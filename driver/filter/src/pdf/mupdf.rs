//! MuPDF-backed XPS -> PDF writer.
//!
//! This module deliberately stays as an external-tool adapter: it resolves
//! `mutool.exe`, writes the buffered XPS to a short-lived temp directory,
//! runs `mutool convert -F pdf`, and streams the resulting PDF bytes back to
//! the caller. The print pipeline orchestration stays in `filter.rs`, and the
//! fallback decision stays in `pdf::resolve_writer`.

#![cfg(windows)]

use crate::core::capture;
use crate::core::error::{FilterError, FilterResult};
use crate::pdf::{PdfRenderTiming, PdfWriter};
use crate::ticket::ParsedPrintTicket;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::core::PCWSTR;

const ENV_EXE: &str = "PRINTDOG_MUPDF_EXE";
const ENV_TIMEOUT_SECS: &str = "PRINTDOG_MUPDF_TIMEOUT_SECS";
const DEFAULT_INSTALL_EXE: &str = r"C:\printdog\tools\mupdf\mutool.exe";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const PIPE_CHUNK_BYTES: usize = 64 * 1024;
const OPENXPS_NS: &str = "http://schemas.openxps.org/oxps/v1.0";
const MSXPS_NS: &str = "http://schemas.microsoft.com/xps/2005/06";

#[derive(Debug)]
pub struct MupdfWriter {
    exe: PathBuf,
    bytes_written: u64,
    last_timing: Option<PdfRenderTiming>,
}

impl MupdfWriter {
    pub fn try_new() -> FilterResult<Self> {
        let exe = resolve_executable().ok_or_else(|| {
            FilterError::Other(anyhow::anyhow!(
                "mutool.exe not found; set {ENV_EXE} or install it at {DEFAULT_INSTALL_EXE}"
            ))
        })?;
        Ok(Self {
            exe,
            bytes_written: 0,
            last_timing: None,
        })
    }
}

impl PdfWriter for MupdfWriter {
    fn begin(&mut self, _sink: &mut dyn Write) -> FilterResult<()> {
        Ok(())
    }

    fn write_page(&mut self, _sink: &mut dyn Write, _xps_page_bytes: &[u8]) -> FilterResult<()> {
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

    fn render_pages(
        &mut self,
        sink: &mut dyn Write,
        xps_bytes: &[u8],
        page_count: u32,
        _ticket: &ParsedPrintTicket,
    ) -> FilterResult<()> {
        let total_started = Instant::now();
        let temp_dir = create_temp_dir()?;
        let input_path = temp_dir.join("input.xps");
        let output_path = temp_dir.join("output.pdf");
        let stdout_path = temp_dir.join("mutool.stdout.log");
        let stderr_path = temp_dir.join("mutool.stderr.log");

        let expected_pages = page_count.max(1);
        let source_cjk_chars = count_xps_unicode_cjk_chars(xps_bytes, expected_pages);
        let normalize_started = Instant::now();
        let prepared_xps = prepare_xps_for_mutool(xps_bytes)?;
        let mut xps_normalize_ms = elapsed_ms(normalize_started);
        let mut attempt = match convert_prepared_xps(
            &self.exe,
            &temp_dir,
            &input_path,
            &output_path,
            &stdout_path,
            &stderr_path,
            xps_bytes,
            prepared_xps,
            expected_pages,
            source_cjk_chars,
        ) {
            Ok(attempt) => attempt,
            Err(err) => {
                retain_or_cleanup_after_failure(&temp_dir);
                return Err(err);
            }
        };
        xps_normalize_ms = xps_normalize_ms.saturating_add(attempt.extra_normalize_ms);

        if attempt_content_coverage_failed(source_cjk_chars, &attempt)
            && attempt.prepared_xps.openxps_compat
            && attempt.prepared_xps.has_clip_attributes
            && !attempt.prepared_xps.clip_removed
        {
            tracing::warn!(
                source_cjk_chars,
                pdf_cjk_chars = attempt.content_check_pdf_cjk,
                "[printdog_filter] mupdf text coverage is low; retrying OpenXPS without Clip attributes"
            );
            let retry_normalize_started = Instant::now();
            let clipless_xps = prepare_xps_for_mutool_clipless(xps_bytes)?;
            xps_normalize_ms = xps_normalize_ms.saturating_add(elapsed_ms(retry_normalize_started));
            attempt = match convert_prepared_xps(
                &self.exe,
                &temp_dir,
                &input_path,
                &output_path,
                &stdout_path,
                &stderr_path,
                xps_bytes,
                clipless_xps,
                expected_pages,
                source_cjk_chars,
            ) {
                Ok(attempt) => attempt,
                Err(err) => {
                    retain_or_cleanup_after_failure(&temp_dir);
                    return Err(err);
                }
            };
            xps_normalize_ms = xps_normalize_ms.saturating_add(attempt.extra_normalize_ms);
        }

        if attempt_content_coverage_failed(source_cjk_chars, &attempt) {
            retain_or_cleanup_after_failure(&temp_dir);
            return Err(mutool_error(
                &self.exe,
                &temp_dir,
                format!(
                    "mutool output text coverage is low: source_cjk={}, pdf_cjk={}",
                    source_cjk_chars, attempt.content_check_pdf_cjk
                ),
                attempt.stdout_bytes,
                attempt.stderr_bytes,
                &stderr_path,
            ));
        }

        let pdf_bytes = std::mem::take(&mut attempt.pdf_bytes);
        let sink_started = Instant::now();
        for chunk in pdf_bytes.chunks(PIPE_CHUNK_BYTES) {
            sink.write_all(chunk)
                .map_err(|e| FilterError::PipeUnavailable(format!("pdf sink write: {e}")))?;
        }
        let sink_ms = elapsed_ms(sink_started);

        let cleanup_started = Instant::now();
        if let Err(err) = fs::remove_dir_all(&temp_dir) {
            tracing::warn!(
                dir = %temp_dir.display(),
                error = %err,
                "[printdog_filter] failed to remove mupdf temp dir"
            );
        }
        let external_cleanup_ms = elapsed_ms(cleanup_started);

        self.bytes_written = pdf_bytes.len() as u64;
        let timing = PdfRenderTiming {
            backend_name: "mupdf".to_string(),
            external_tool: Some(self.exe.display().to_string()),
            external_exit_code: attempt.exit_code,
            external_stdout_bytes: attempt.stdout_bytes,
            external_stderr_bytes: attempt.stderr_bytes,
            external_input_write_ms: attempt.external_input_write_ms,
            external_process_ms: attempt.external_process_ms,
            external_output_read_ms: attempt.external_output_read_ms,
            external_cleanup_ms,
            xps_normalized: attempt.prepared_xps.changed(),
            xps_openxps_compat: attempt.prepared_xps.openxps_compat,
            xps_clip_removed: attempt.prepared_xps.clip_removed,
            xps_page_scaled: false,
            xps_normalize_ms,
            xps_normalized_bytes: if attempt.prepared_xps.changed() {
                Some(attempt.mutool_input_bytes)
            } else {
                None
            },
            content_check_source_cjk: source_cjk_chars,
            content_check_pdf_cjk: attempt.content_check_pdf_cjk,
            pages: expected_pages,
            content_ms: attempt.external_process_ms,
            save_ms: attempt.external_output_read_ms,
            sink_ms,
            total_ms: elapsed_ms(total_started),
            ..Default::default()
        };
        self.last_timing = Some(timing.clone());

        tracing::info!(
            target: "printdog::perf",
            backend = "mupdf",
            tool = %self.exe.display(),
            pages = expected_pages,
            xps_bytes = xps_bytes.len() as u64,
            xps_normalized = timing.xps_normalized,
            xps_openxps_compat = timing.xps_openxps_compat,
            xps_clip_removed = timing.xps_clip_removed,
            xps_page_scaled = timing.xps_page_scaled,
            normalized_xps_bytes = attempt.mutool_input_bytes,
            xps_normalize_ms,
            pdf_bytes = pdf_bytes.len() as u64,
            content_check_source_cjk = source_cjk_chars,
            content_check_pdf_cjk = timing.content_check_pdf_cjk,
            external_exit_code = ?timing.external_exit_code,
            external_stdout_bytes = timing.external_stdout_bytes,
            external_stderr_bytes = timing.external_stderr_bytes,
            external_input_write_ms = timing.external_input_write_ms,
            external_process_ms = timing.external_process_ms,
            external_output_read_ms = timing.external_output_read_ms,
            external_cleanup_ms,
            sink_ms,
            total_ms = timing.total_ms,
            "[printdog_filter] mupdf render timing"
        );
        Ok(())
    }
}

fn run_mutool(
    exe: &Path,
    input_path: &Path,
    output_path: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> FilterResult<i32> {
    let stdout = File::create(stdout_path)?;
    let stderr = File::create(stderr_path)?;
    let mut child = Command::new(exe)
        .arg("convert")
        .arg("-F")
        .arg("pdf")
        .arg("-o")
        .arg(output_path)
        .arg(input_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| {
            FilterError::Other(anyhow::anyhow!(
                "failed to start mutool.exe at {}: {e}",
                exe.display()
            ))
        })?;

    let timeout = command_timeout();
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(FilterError::Other(anyhow::anyhow!(
                "mutool conversion timed out after {}s",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn run_mutool_text_extract(
    exe: &Path,
    pdf_path: &Path,
    text_path: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> FilterResult<i32> {
    let stdout = File::create(stdout_path)?;
    let stderr = File::create(stderr_path)?;
    let mut child = Command::new(exe)
        .arg("draw")
        .arg("-F")
        .arg("txt")
        .arg("-o")
        .arg(text_path)
        .arg(pdf_path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| {
            FilterError::Other(anyhow::anyhow!(
                "failed to start mutool.exe at {}: {e}",
                exe.display()
            ))
        })?;

    let timeout = command_timeout();
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(FilterError::Other(anyhow::anyhow!(
                "mutool text extraction timed out after {}s",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

struct ConversionAttempt {
    prepared_xps: PreparedXps,
    pdf_bytes: Vec<u8>,
    mutool_input_bytes: u64,
    exit_code: Option<i32>,
    stdout_bytes: u64,
    stderr_bytes: u64,
    external_input_write_ms: u64,
    external_process_ms: u64,
    external_output_read_ms: u64,
    content_check_pdf_cjk: u32,
    extra_normalize_ms: u64,
}

fn convert_prepared_xps(
    exe: &Path,
    temp_dir: &Path,
    input_path: &Path,
    output_path: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    original_xps: &[u8],
    prepared_xps: PreparedXps,
    expected_pages: u32,
    source_cjk_chars: u32,
) -> FilterResult<ConversionAttempt> {
    let mutool_input = prepared_xps.as_slice(original_xps);
    let mutool_input_bytes = mutool_input.len() as u64;
    let xps_normalized = prepared_xps.changed();
    if xps_normalized {
        tracing::info!(
            xps_bytes = original_xps.len() as u64,
            normalized_xps_bytes = mutool_input_bytes,
            openxps_compat = prepared_xps.openxps_compat,
            clip_removed = prepared_xps.clip_removed,
            "[printdog_filter] prepared XPS for mupdf"
        );
    }

    let input_write_started = Instant::now();
    fs::write(input_path, mutool_input)?;
    let external_input_write_ms = elapsed_ms(input_write_started);

    let process_started = Instant::now();
    let status = run_mutool(exe, input_path, output_path, stdout_path, stderr_path);
    let external_process_ms = elapsed_ms(process_started);

    let stdout_bytes = file_len(stdout_path);
    let stderr_bytes = file_len(stderr_path);

    let exit_code = match status {
        Ok(code) => Some(code),
        Err(err) => {
            return Err(mutool_error(
                exe,
                temp_dir,
                format!("{err}"),
                stdout_bytes,
                stderr_bytes,
                stderr_path,
            ));
        }
    };

    if exit_code != Some(0) {
        return Err(mutool_error(
            exe,
            temp_dir,
            format!("mutool exited with code {}", exit_code.unwrap_or(-1)),
            stdout_bytes,
            stderr_bytes,
            stderr_path,
        ));
    }

    let output_read_started = Instant::now();
    let pdf_bytes = fs::read(output_path)?;
    let external_output_read_ms = elapsed_ms(output_read_started);
    if !pdf_bytes.starts_with(b"%PDF-") {
        return Err(mutool_error(
            exe,
            temp_dir,
            "mutool output is not a PDF".to_string(),
            stdout_bytes,
            stderr_bytes,
            stderr_path,
        ));
    }
    if let Some(actual_pages) = count_pdf_pages(&pdf_bytes) {
        if actual_pages != expected_pages {
            return Err(mutool_error(
                exe,
                temp_dir,
                format!(
                    "mutool output page count mismatch: expected {expected_pages}, got {actual_pages}"
                ),
                stdout_bytes,
                stderr_bytes,
                stderr_path,
            ));
        }
    }

    let content_check_pdf_cjk = if should_check_text_coverage(source_cjk_chars, &prepared_xps) {
        extract_pdf_cjk_count(exe, output_path, temp_dir).unwrap_or(0)
    } else {
        0
    };

    Ok(ConversionAttempt {
        prepared_xps,
        pdf_bytes,
        mutool_input_bytes,
        exit_code,
        stdout_bytes,
        stderr_bytes,
        external_input_write_ms,
        external_process_ms,
        external_output_read_ms,
        content_check_pdf_cjk,
        extra_normalize_ms: 0,
    })
}

fn extract_pdf_cjk_count(exe: &Path, pdf_path: &Path, temp_dir: &Path) -> Option<u32> {
    let text_path = temp_dir.join("mutool.text.txt");
    let stdout_path = temp_dir.join("mutool.text.stdout.log");
    let stderr_path = temp_dir.join("mutool.text.stderr.log");
    let status =
        run_mutool_text_extract(exe, pdf_path, &text_path, &stdout_path, &stderr_path).ok()?;
    if status != 0 {
        return None;
    }
    let text = fs::read_to_string(text_path).ok()?;
    Some(count_cjk_chars(&text))
}

fn resolve_executable() -> Option<PathBuf> {
    candidate_paths()
        .into_iter()
        .filter_map(expand_executable_candidate)
        .find(|path| path.is_file())
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(value) = std::env::var_os(ENV_EXE) {
        paths.push(PathBuf::from(clean_os_path(value)));
    }
    paths.push(PathBuf::from(DEFAULT_INSTALL_EXE));
    if let Some(dir) = current_module_directory() {
        paths.push(dir.join("mutool.exe"));
        paths.push(dir.join("tools").join("mupdf").join("mutool.exe"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("mutool.exe"));
            paths.push(dir.join("tools").join("mupdf").join("mutool.exe"));
            for ancestor in dir.ancestors().take(4) {
                paths.push(ancestor.join("tools").join("mupdf").join("mutool.exe"));
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path_var).map(|dir| dir.join("mutool.exe")));
    }
    paths
}

fn expand_executable_candidate(path: PathBuf) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    if path.is_dir() {
        Some(path.join("mutool.exe"))
    } else {
        Some(path)
    }
}

fn clean_os_path(value: OsString) -> OsString {
    let s = value.to_string_lossy();
    let trimmed = s.trim().trim_matches('"').trim_matches('\'');
    OsString::from(trimmed)
}

fn command_timeout() -> Duration {
    std::env::var(ENV_TIMEOUT_SECS)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(120))
}

fn create_temp_dir() -> FilterResult<PathBuf> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir = capture::effective_log_dir().join("mupdf-tmp").join(format!(
        "{}-{}-{}",
        std::process::id(),
        now,
        id
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn retain_or_cleanup_after_failure(temp_dir: &Path) {
    if capture::config().retention_days > 0 {
        tracing::warn!(
            dir = %temp_dir.display(),
            "[printdog_filter] retaining failed mupdf temp dir for diagnostics"
        );
        return;
    }
    if let Err(err) = fs::remove_dir_all(temp_dir) {
        tracing::warn!(
            dir = %temp_dir.display(),
            error = %err,
            "[printdog_filter] failed to remove failed mupdf temp dir"
        );
    }
}

fn mutool_error(
    exe: &Path,
    temp_dir: &Path,
    reason: String,
    stdout_bytes: u64,
    stderr_bytes: u64,
    stderr_path: &Path,
) -> FilterError {
    let stderr = read_text_prefix(stderr_path, 4000);
    FilterError::Other(anyhow::anyhow!(
        "mupdf conversion failed: {reason}; tool={}; temp_dir={}; stdout_bytes={}; stderr_bytes={}; stderr={}",
        exe.display(),
        temp_dir.display(),
        stdout_bytes,
        stderr_bytes,
        stderr.unwrap_or_else(|| "-".to_string())
    ))
}

fn read_text_prefix(path: &Path, max_chars: usize) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(truncate_chars(&text, max_chars))
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in value.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

struct PreparedXps {
    bytes: Option<Vec<u8>>,
    piece_normalized: bool,
    openxps_compat: bool,
    clip_removed: bool,
    has_clip_attributes: bool,
}

impl PreparedXps {
    fn as_slice<'a>(&'a self, original: &'a [u8]) -> &'a [u8] {
        self.bytes.as_deref().unwrap_or(original)
    }

    fn changed(&self) -> bool {
        self.piece_normalized || self.openxps_compat || self.clip_removed
    }
}

fn prepare_xps_for_mutool(xps_bytes: &[u8]) -> FilterResult<PreparedXps> {
    prepare_xps_for_mutool_variant(xps_bytes, false)
}

fn prepare_xps_for_mutool_clipless(xps_bytes: &[u8]) -> FilterResult<PreparedXps> {
    prepare_xps_for_mutool_variant(xps_bytes, true)
}

fn prepare_xps_for_mutool_variant(
    xps_bytes: &[u8],
    remove_clip: bool,
) -> FilterResult<PreparedXps> {
    let has_piecewise_parts = crate::xps::opc::has_piecewise_parts(xps_bytes);
    let normalized = crate::xps::opc::normalize_piecewise_package(xps_bytes);
    if has_piecewise_parts && normalized.is_none() {
        return Err(FilterError::Other(anyhow::anyhow!(
            "XPS contains OPC piece parts, but piecewise normalization failed validation"
        )));
    }
    let piece_normalized = normalized.is_some();
    let current = normalized.as_deref().unwrap_or(xps_bytes);
    let has_clip_attributes = contains_bytes(current, b"Clip=");

    let openxps_compat = contains_bytes(current, OPENXPS_NS.as_bytes());
    let clip_removed = remove_clip && has_clip_attributes;
    let rewritten = rewrite_xps_xml_for_mutool(current, clip_removed)?;
    let bytes = if openxps_compat || clip_removed {
        Some(rewritten)
    } else {
        normalized
    };

    Ok(PreparedXps {
        bytes,
        piece_normalized,
        openxps_compat,
        clip_removed,
        has_clip_attributes,
    })
}

fn rewrite_xps_xml_for_mutool(xps_bytes: &[u8], remove_clip: bool) -> FilterResult<Vec<u8>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(xps_bytes))
        .map_err(|err| zip_to_filter_error("open XPS zip for MuPDF compatibility rewrite", err))?;
    let mut out = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut out));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);

        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|err| {
                zip_to_filter_error("read XPS zip entry for MuPDF compatibility rewrite", err)
            })?;
            let name = entry.name().to_string();
            if entry.is_dir() {
                writer.add_directory(name, opts).map_err(|err| {
                    zip_to_filter_error(
                        "write XPS zip directory for MuPDF compatibility rewrite",
                        err,
                    )
                })?;
                continue;
            }

            let mut bytes = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut bytes)?;
            if is_xmlish_part_name(&name)
                && (contains_bytes(&bytes, OPENXPS_NS.as_bytes())
                    || (remove_clip && contains_bytes(&bytes, b"Clip=")))
            {
                let text = String::from_utf8(bytes).map_err(|err| {
                    FilterError::Other(anyhow::anyhow!(
                        "OpenXPS XML part is not UTF-8: {name}: {err}"
                    ))
                })?;
                let text = text.replace(OPENXPS_NS, MSXPS_NS);
                let text = if remove_clip {
                    strip_clip_attributes(&text)
                } else {
                    text
                };
                bytes = text.into_bytes();
            }
            writer.start_file(name, opts).map_err(|err| {
                zip_to_filter_error("write XPS zip file for MuPDF compatibility rewrite", err)
            })?;
            writer.write_all(&bytes)?;
        }

        writer.finish().map_err(|err| {
            zip_to_filter_error("finish XPS zip for MuPDF compatibility rewrite", err)
        })?;
        Ok(out)
    }
}

fn zip_to_filter_error(action: &str, err: zip::result::ZipError) -> FilterError {
    FilterError::Other(anyhow::anyhow!("{action}: {err}"))
}

fn is_xmlish_part_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".xml")
        || lower.ends_with(".rels")
        || lower.ends_with(".fdseq")
        || lower.ends_with(".fdoc")
        || lower.ends_with(".fpage")
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    find_bytes(haystack, needle).is_some()
}

fn strip_clip_attributes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_whitespace() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }

        let whitespace_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = if bytes[i..].starts_with(b"Clip=\"") {
            Some(b'"')
        } else if bytes[i..].starts_with(b"Clip='") {
            Some(b'\'')
        } else {
            None
        };
        let Some(quote) = quote else {
            out.extend_from_slice(&bytes[whitespace_start..i]);
            continue;
        };

        i += b"Clip=".len() + 1;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i < bytes.len() {
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

const CONTENT_CHECK_MIN_SOURCE_CJK: u32 = 100;
const CONTENT_CHECK_MIN_COVERAGE_PER_MILLE: u32 = 850;

fn should_check_text_coverage(source_cjk_chars: u32, prepared_xps: &PreparedXps) -> bool {
    prepared_xps.openxps_compat && source_cjk_chars >= CONTENT_CHECK_MIN_SOURCE_CJK
}

fn attempt_content_coverage_failed(source_cjk_chars: u32, attempt: &ConversionAttempt) -> bool {
    should_check_text_coverage(source_cjk_chars, &attempt.prepared_xps)
        && content_coverage_failed(source_cjk_chars, attempt.content_check_pdf_cjk)
}

fn content_coverage_failed(source_cjk_chars: u32, pdf_cjk_chars: u32) -> bool {
    source_cjk_chars >= CONTENT_CHECK_MIN_SOURCE_CJK
        && u64::from(pdf_cjk_chars) * 1000
            < u64::from(source_cjk_chars) * u64::from(CONTENT_CHECK_MIN_COVERAGE_PER_MILLE)
}

fn count_xps_unicode_cjk_chars(xps_bytes: &[u8], page_count: u32) -> u32 {
    let mut count = 0u32;
    for page_index in 0..page_count {
        let Some(xml) = crate::xps::extract_fixed_page_xml(xps_bytes, page_index) else {
            continue;
        };
        count = count.saturating_add(count_glyph_unicode_cjk_chars(&xml));
    }
    count
}

fn count_glyph_unicode_cjk_chars(xml: &str) -> u32 {
    let mut reader = quick_xml::Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut count = 0u32;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(elem))
            | Ok(quick_xml::events::Event::Empty(elem)) => {
                if elem.name().as_ref().eq_ignore_ascii_case(b"Glyphs") {
                    count = count.saturating_add(
                        attr_string(&elem, b"UnicodeString")
                            .map(|value| count_cjk_chars(&value))
                            .unwrap_or(0),
                    );
                }
            }
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    count
}

fn attr_string(elem: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<String> {
    elem.attributes()
        .with_checks(false)
        .filter_map(Result::ok)
        .find(|attr| attr.key.as_ref().eq_ignore_ascii_case(key))
        .and_then(|attr| {
            let raw = String::from_utf8_lossy(attr.value.as_ref());
            quick_xml::escape::unescape(&raw)
                .ok()
                .map(|value| value.into_owned())
        })
}

fn count_cjk_chars(text: &str) -> u32 {
    text.chars().filter(|ch| is_cjk_char(*ch)).count() as u32
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xf900..=0xfaff
            | 0x20000..=0x2a6df
            | 0x2a700..=0x2b73f
            | 0x2b740..=0x2b81f
            | 0x2b820..=0x2ceaf
            | 0x2ceb0..=0x2ebef
            | 0x30000..=0x3134f
    )
}

fn count_pdf_pages(pdf_bytes: &[u8]) -> Option<u32> {
    if !pdf_bytes.starts_with(b"%PDF-") {
        return None;
    }

    let mut count = 0u32;
    let mut offset = 0usize;
    while let Some(pos) = find_bytes(&pdf_bytes[offset..], b"/Type") {
        let mut idx = offset + pos + b"/Type".len();
        while idx < pdf_bytes.len() && pdf_bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if !pdf_bytes[idx..].starts_with(b"/Page") {
            offset = idx.saturating_add(1);
            continue;
        }
        let after = idx + b"/Page".len();
        if after < pdf_bytes.len() && is_pdf_name_byte(pdf_bytes[after]) {
            offset = after;
            continue;
        }
        count = count.saturating_add(1);
        offset = after;
    }

    if count > 0 { Some(count) } else { None }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn is_pdf_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'!' | b'#'..=b'&' | b'*'..=b'+' | b'-'..=b'.')
}

fn current_module_directory() -> Option<PathBuf> {
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(current_module_directory as *const () as *const u16),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    #[test]
    fn expand_candidate_accepts_directory_or_exe_path() {
        assert!(expand_executable_candidate(PathBuf::new()).is_none());
        assert_eq!(
            expand_executable_candidate(PathBuf::from(r"C:\tools\mupdf\mutool.exe")),
            Some(PathBuf::from(r"C:\tools\mupdf\mutool.exe"))
        );
    }

    #[test]
    fn truncate_chars_marks_truncated_text() {
        assert_eq!(truncate_chars("abcdef", 3), "abc...");
        assert_eq!(truncate_chars("abc", 3), "abc");
    }

    #[test]
    fn count_pdf_pages_counts_page_objects_not_pages_tree() {
        let pdf = br#"%PDF-1.7
1 0 obj
<< /Type /Pages /Kids [2 0 R 3 0 R] /Count 2 >>
endobj
2 0 obj
<< /Type /Page /Parent 1 0 R >>
endobj
3 0 obj
<< /Type/Page/Parent 1 0 R >>
endobj
"#;

        assert_eq!(count_pdf_pages(pdf), Some(2));
    }

    #[test]
    fn count_pdf_pages_returns_none_for_non_pdf_or_no_pages() {
        assert_eq!(count_pdf_pages(b"not a pdf"), None);
        assert_eq!(count_pdf_pages(b"%PDF-1.7\n<< /Type /Pages >>"), None);
    }

    #[test]
    fn prepare_xps_for_mutool_rewrites_openxps_namespace() {
        let xps = synth_xps_with_fixed_page(
            br#"<FixedPage Width="100" Height="100" xmlns="http://schemas.openxps.org/oxps/v1.0"><Glyphs UnicodeString="hello"/></FixedPage>"#,
        );
        let prepared = prepare_xps_for_mutool(&xps).unwrap();

        assert!(prepared.openxps_compat);
        let bytes = prepared.as_slice(&xps);
        assert!(!contains_bytes(bytes, OPENXPS_NS.as_bytes()));
        assert!(contains_bytes(bytes, MSXPS_NS.as_bytes()));
    }

    #[test]
    fn prepare_xps_for_mutool_leaves_msxps_namespace_unchanged() {
        let xps = synth_xps_with_fixed_page(
            br##"<FixedPage Width="100" Height="100" xmlns="http://schemas.microsoft.com/xps/2005/06"><Path Fill="#FF000000" Data="M 0,0 L 10,10"/></FixedPage>"##,
        );
        let prepared = prepare_xps_for_mutool(&xps).unwrap();

        assert!(!prepared.changed());
        assert_eq!(prepared.as_slice(&xps), xps.as_slice());
    }

    #[test]
    fn prepare_xps_for_mutool_clipless_removes_clip_attributes() {
        let page_xml = r#"<FixedPage Width="100" Height="100" xmlns="http://schemas.openxps.org/oxps/v1.0"><Canvas Clip="M 0,0 L 1,1 z"><Glyphs Clip="M 0,0 L 1,1 z" UnicodeString="口腔卫生"/></Canvas></FixedPage>"#;
        let xps = synth_xps_with_fixed_page(page_xml.as_bytes());
        let prepared = prepare_xps_for_mutool_clipless(&xps).unwrap();

        assert!(prepared.openxps_compat);
        assert!(prepared.clip_removed);
        let bytes = prepared.as_slice(&xps);
        assert!(!contains_bytes(bytes, b"Clip="));
        assert!(contains_bytes(bytes, "口腔卫生".as_bytes()));
    }

    #[test]
    fn count_glyph_unicode_cjk_chars_reads_escaped_unicode_strings() {
        let xml = r#"<FixedPage><Glyphs UnicodeString="口腔&#x536B;生 abc"/><Glyphs UnicodeString="{}"/></FixedPage>"#;

        assert_eq!(count_glyph_unicode_cjk_chars(xml), 4);
    }

    #[test]
    fn content_coverage_failed_uses_cjk_threshold() {
        assert!(!content_coverage_failed(99, 0));
        assert!(content_coverage_failed(100, 84));
        assert!(!content_coverage_failed(100, 85));
    }

    #[test]
    fn integration_renders_minimal_xps_with_real_mutool_when_available() {
        if !real_mutool_available_or_requested() {
            return;
        }

        let mut writer = MupdfWriter::try_new().expect("mutool.exe should resolve");
        let xps = synth_minimal_xps();
        let mut pdf = Vec::new();

        writer
            .render_pages(&mut pdf, &xps, 1, &ParsedPrintTicket::default())
            .expect("mutool should convert minimal XPS to PDF");

        assert!(pdf.starts_with(b"%PDF-"), "output is not a PDF");
        assert_eq!(writer.bytes_written(), pdf.len() as u64);

        let timing = writer.render_timing().expect("render timing");
        assert_eq!(timing.backend_name, "mupdf");
        assert_eq!(timing.external_exit_code, Some(0));
        assert!(!timing.xps_normalized);
        assert!(!timing.xps_clip_removed);
        assert_eq!(timing.pages, 1);
        let expected_tool = writer.exe.display().to_string();
        assert_eq!(
            timing.external_tool.as_deref(),
            Some(expected_tool.as_str())
        );
    }

    #[test]
    fn integration_normalizes_piecewise_xps_with_real_mutool_when_available() {
        if !real_mutool_available_or_requested() {
            return;
        }

        let mut writer = MupdfWriter::try_new().expect("mutool.exe should resolve");
        let xps = synth_piecewise_minimal_xps();
        let mut pdf = Vec::new();

        writer
            .render_pages(&mut pdf, &xps, 1, &ParsedPrintTicket::default())
            .expect("mutool should convert normalized piecewise XPS to PDF");

        assert!(pdf.starts_with(b"%PDF-"), "output is not a PDF");
        assert_eq!(writer.bytes_written(), pdf.len() as u64);

        let timing = writer.render_timing().expect("render timing");
        assert_eq!(timing.backend_name, "mupdf");
        assert_eq!(timing.external_exit_code, Some(0));
        assert!(timing.xps_normalized);
        assert!(timing.xps_normalized_bytes.unwrap_or(0) > 0);
        assert_eq!(timing.pages, 1);
    }

    #[test]
    fn integration_auto_renders_xps_fixture_from_env() {
        let Some(path) = std::env::var_os("PRINTDOG_MUPDF_XPS_FIXTURE") else {
            return;
        };
        if !real_mutool_available_or_requested() {
            return;
        }

        let path = PathBuf::from(path);
        let xps = std::fs::read(&path).expect("read PRINTDOG_MUPDF_XPS_FIXTURE");
        let page_count = crate::xps::count_pages(&xps).unwrap_or(1).max(1);
        let mut writer =
            crate::pdf::resolve_writer(crate::pdf::PdfBackend::Auto).expect("resolve auto writer");
        let mut pdf = Vec::new();
        let started = Instant::now();
        let ticket = if std::env::var("PRINTDOG_MUPDF_TEST_A5_LANDSCAPE")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            ParsedPrintTicket {
                paper_width_mm: Some(148.0),
                paper_height_mm: Some(210.0),
                orientation: Some("landscape".to_string()),
                ..Default::default()
            }
        } else {
            ParsedPrintTicket::default()
        };

        writer
            .render_pages(&mut pdf, &xps, page_count, &ticket)
            .expect("auto backend should convert fixture XPS to PDF");

        assert!(pdf.starts_with(b"%PDF-"), "output is not a PDF");
        let timing = writer.render_timing().expect("render timing");
        assert_eq!(count_pdf_pages(&pdf), Some(page_count));
        eprintln!(
            "auto fixture rendered path={} xps_bytes={} pdf_bytes={} page_count={} backend={} normalized={} openxps_compat={} clip_removed={} page_scaled={} normalized_bytes={:?} source_cjk={} pdf_cjk={} normalize_ms={} process_ms={} parse_ms={} acquire_ms={} document_ms={} font_ms={} page_create_ms={} content_ms={} glyph_ms={} image_ms={} stroke_ms={} glyph_runs={} merged_glyph_runs={} text_objects={} image_refs={} stroke_paths={} stroke_groups={} save_ms={} sink_ms={} total_ms={} wall_ms={}",
            path.display(),
            xps.len(),
            pdf.len(),
            page_count,
            timing.backend_name,
            timing.xps_normalized,
            timing.xps_openxps_compat,
            timing.xps_clip_removed,
            timing.xps_page_scaled,
            timing.xps_normalized_bytes,
            timing.content_check_source_cjk,
            timing.content_check_pdf_cjk,
            timing.xps_normalize_ms,
            timing.external_process_ms,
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
    fn integration_strict_mupdf_renders_xps_fixture_from_env() {
        let Some(path) = std::env::var_os("PRINTDOG_MUPDF_STRICT_XPS_FIXTURE") else {
            return;
        };
        if !real_mutool_available_or_requested() {
            return;
        }

        let path = PathBuf::from(path);
        let xps = std::fs::read(&path).expect("read PRINTDOG_MUPDF_STRICT_XPS_FIXTURE");
        let page_count = crate::xps::count_pages(&xps).unwrap_or(1).max(1);
        let mut writer = MupdfWriter::try_new().expect("mutool.exe should resolve");
        let mut pdf = Vec::new();

        writer
            .render_pages(&mut pdf, &xps, page_count, &ParsedPrintTicket::default())
            .expect("strict mutool should convert fixture XPS to PDF");

        assert!(pdf.starts_with(b"%PDF-"), "output is not a PDF");
        assert_eq!(count_pdf_pages(&pdf), Some(page_count));
    }

    fn real_mutool_available_or_requested() -> bool {
        let run_requested = std::env::var("PRINTDOG_RUN_MUPDF_INTEGRATION")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        if !run_requested && resolve_executable().is_none() {
            eprintln!(
                "skipping MuPDF integration test: mutool.exe not found; set PRINTDOG_MUPDF_EXE or PRINTDOG_RUN_MUPDF_INTEGRATION=1"
            );
            return false;
        }
        true
    }

    fn synth_minimal_xps() -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="fdseq" ContentType="application/vnd.ms-package.xps-fixeddocumentsequence+xml"/>
  <Default Extension="fdoc" ContentType="application/vnd.ms-package.xps-fixeddocument+xml"/>
  <Default Extension="fpage" ContentType="application/vnd.ms-package.xps-fixedpage+xml"/>
</Types>"#,
            )
            .unwrap();

            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
            )
            .unwrap();

            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="/Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
            )
            .unwrap();

            zip.start_file("Documents/1/FixedDocument.fdoc", opts)
                .unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="/Documents/1/Pages/1.fpage"/>
</FixedDocument>"#,
            )
            .unwrap();

            zip.start_file("Documents/1/Pages/1.fpage", opts).unwrap();
            zip.write_all(
                br##"<?xml version="1.0" encoding="utf-8"?>
<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="200" Height="200" xml:lang="en-US">
  <Path Fill="#FF336699" Data="M 20,20 L 180,20 L 180,180 L 20,180 Z"/>
</FixedPage>"##,
            )
            .unwrap();

            zip.finish().unwrap();
        }
        buf
    }

    fn synth_xps_with_fixed_page(page_xml: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(b"").unwrap();
            zip.start_file("Documents/1/Pages/1.fpage", opts).unwrap();
            zip.write_all(page_xml).unwrap();
            zip.finish().unwrap();
        }
        buf
    }

    fn synth_piecewise_minimal_xps() -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zip = ZipWriter::new(Cursor::new(&mut buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

            zip.start_file("[Content_Types].xml", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="fdseq" ContentType="application/vnd.ms-package.xps-fixeddocumentsequence+xml"/>
  <Default Extension="fdoc" ContentType="application/vnd.ms-package.xps-fixeddocument+xml"/>
  <Default Extension="fpage" ContentType="application/vnd.ms-package.xps-fixedpage+xml"/>
</Types>"#,
            )
            .unwrap();

            zip.start_file("_rels/.rels", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/xps/2005/06/fixedrepresentation" Target="/FixedDocumentSequence.fdseq"/>
</Relationships>"#,
            )
            .unwrap();

            zip.start_file("FixedDocumentSequence.fdseq", opts).unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocumentSequence xmlns="http://schemas.microsoft.com/xps/2005/06">
  <DocumentReference Source="/Documents/1/FixedDocument.fdoc"/>
</FixedDocumentSequence>"#,
            )
            .unwrap();

            zip.start_file("Documents/1/FixedDocument.fdoc", opts)
                .unwrap();
            zip.write_all(
                br#"<?xml version="1.0" encoding="utf-8"?>
<FixedDocument xmlns="http://schemas.microsoft.com/xps/2005/06">
  <PageContent Source="/Documents/1/Pages/1.fpage"/>
</FixedDocument>"#,
            )
            .unwrap();

            zip.start_file("Documents/1/Pages/1.fpage/[0].piece", opts)
                .unwrap();
            zip.write_all(
                br##"<?xml version="1.0" encoding="utf-8"?>
<FixedPage xmlns="http://schemas.microsoft.com/xps/2005/06" Width="200" Height="200" xml:lang="en-US">
  <Path Fill="#FF336699" "##,
            )
            .unwrap();
            zip.start_file("Documents/1/Pages/1.fpage/[1].last.piece", opts)
                .unwrap();
            zip.write_all(br#"Data="M 20,20 L 180,20 L 180,180 L 20,180 Z"/></FixedPage>"#)
                .unwrap();

            zip.finish().unwrap();
        }
        buf
    }
}
