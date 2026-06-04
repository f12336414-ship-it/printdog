//! Filter-side capture configuration: where per-job diagnostics metadata,
//! rolling logs, and exception logs are written.
//!
//! The filter is loaded by `PrintFilterPipelineSvc.exe` under LocalService
//! and has historically been configured by environment variables only. This
//! module lets an operator point capture output at a directory of their
//! choosing via a `[capture]` section in the shared `printdog.toml`:
//!
//! ```toml
//! [capture]
//! pdf_dir = "D:/PrintDogOut"      # daemon-owned flat PDF output.
//! log_dir = "D:/PrintDogLogs"     # logs + diagnostics. empty = %ProgramData%.
//! retention_days = 7              # opt in to per-job metadata diagnostics + prune
//!                                 # them older than N days. DEFAULT IS 0
//!                                 # (diagnostics off, errors only) so a
//!                                 # fresh install never writes per-job metadata.
//! log_level = "info"              # error|warn|info|debug|trace
//! ```
//!
//! Only the `[capture]` section is read; every other section the daemon
//! defines is ignored. Parsing is lenient — a missing file, a missing
//! section, or malformed TOML all degrade to the all-default config so a
//! configuration mistake can never take the print pipeline down.

use crate::core::error::FilterError;
use crate::ticket::ParsedPrintTicket;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Diagnostics retention used when `[capture]` is absent or omits
/// `retention_days`. `0` = diagnostics off: a fresh install (or any config
/// without an explicit `retention_days`) writes no per-job diagnostics, which
/// keeps the print hot path and disk usage clean in production. Operators opt
/// in by setting `retention_days > 0`.
const DEFAULT_RETENTION_DAYS: u32 = 0;

/// Pruning can be expensive on a busy production server because it scans the
/// diagnostics tree. Keep it out of the per-print hot path.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Resolved filter capture configuration.
#[derive(Debug, Clone)]
pub struct CaptureConfig {
    /// Daemon-owned flat PDF output directory. Parsed for shared-config
    /// compatibility; the filter does not write PDF copies.
    pub pdf_dir: Option<PathBuf>,
    /// Directory for the rolling log + per-job diagnostics. `None` = fall
    /// back to `%ProgramData%\PrintDog\filter`.
    pub log_dir: Option<PathBuf>,
    /// Diagnostics retention in days. `0` disables diagnostics entirely;
    /// exception logs are still written.
    pub retention_days: u32,
    /// Tracing level override (`error|warn|info|debug|trace`). `None` =
    /// `info`. `PRINTDOG_FILTER_RUST_LOG` still wins over this.
    pub log_level: Option<String>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            pdf_dir: None,
            log_dir: None,
            retention_days: DEFAULT_RETENTION_DAYS,
            log_level: None,
        }
    }
}

/// Process-wide capture config, parsed once on first use. Config changes
/// require a `PrintFilterPipelineSvc` restart to take effect.
pub fn config() -> &'static CaptureConfig {
    static CONFIG: OnceLock<CaptureConfig> = OnceLock::new();
    CONFIG.get_or_init(load_config)
}

/// Resolved log/diagnostics directory, decided once on first use (a single
/// writability probe, then cached).
pub fn effective_log_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| effective_log_dir_for(config()))
        .as_path()
}

fn load_config() -> CaptureConfig {
    let Some(path) = locate_config_file() else {
        return CaptureConfig::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(raw) => parse_capture(&raw),
        Err(_) => CaptureConfig::default(),
    }
}

/// Locate `printdog.toml`: explicit `PRINTDOG_CONFIG` env var, then the
/// installer's `C:\printdog\printdog.toml`, then `%ProgramData%`.
fn locate_config_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PRINTDOG_CONFIG") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let installed = PathBuf::from(r"C:\printdog\printdog.toml");
    if installed.is_file() {
        return Some(installed);
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        let p = PathBuf::from(pd).join("PrintDog").join("printdog.toml");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Parse the `[capture]` section out of a TOML document. Any other section
/// is ignored; malformed input degrades to the default config.
fn parse_capture(toml_text: &str) -> CaptureConfig {
    #[derive(serde::Deserialize)]
    struct RootToml {
        capture: Option<RawCapture>,
    }
    #[derive(serde::Deserialize)]
    struct RawCapture {
        pdf_dir: Option<String>,
        log_dir: Option<String>,
        retention_days: Option<u32>,
        log_level: Option<String>,
    }

    let Ok(root) = toml::from_str::<RootToml>(toml_text) else {
        return CaptureConfig::default();
    };
    let Some(raw) = root.capture else {
        return CaptureConfig::default();
    };
    CaptureConfig {
        pdf_dir: clean_dir(raw.pdf_dir),
        log_dir: clean_dir(raw.log_dir),
        retention_days: raw.retention_days.unwrap_or(DEFAULT_RETENTION_DAYS),
        log_level: raw
            .log_level
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
    }
}

/// Trim a configured directory string; an empty string means "not set".
fn clean_dir(value: Option<String>) -> Option<PathBuf> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// `%ProgramData%\PrintDog\filter` — the LocalService-writable fallback.
fn programdata_filter_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("PrintDog").join("filter")
}

/// Pick the log directory for `cfg`: the configured `log_dir` if it can be
/// created and written, else the `%ProgramData%` fallback.
fn effective_log_dir_for(cfg: &CaptureConfig) -> PathBuf {
    if let Some(dir) = &cfg.log_dir {
        if dir_is_writable(dir) {
            return dir.clone();
        }
        tracing::warn!(
            dir = %dir.display(),
            "[printdog_filter] configured log_dir not writable; using %ProgramData% fallback"
        );
    }
    programdata_filter_dir()
}

/// True if `dir` can be created and a probe file written + removed there.
fn dir_is_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".printdog-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// `<log_dir>\diagnostics\<job_uuid>` — the per-job diagnostics folder.
pub fn diagnostics_dir(job_uuid: &str) -> PathBuf {
    effective_log_dir().join("diagnostics").join(job_uuid)
}

/// Write the per-job metadata + ticket JSON into
/// `<log_dir>\diagnostics\<job_uuid>\`. Caller gates this on
/// `retention_days > 0`. Best-effort.
///
/// We intentionally do not persist the input PDF/XPS bytes here. The daemon
/// and redb timing logs keep the searchable attributes, while diagnostics stay
/// small enough to leave enabled during a production batch.
pub fn write_diagnostics(job_uuid: &str, metadata_json: &str, ticket_json: &str) {
    let dir = diagnostics_dir(job_uuid);
    write_diagnostics_in(&dir, metadata_json, ticket_json);
}

fn write_diagnostics_in(dir: &Path, metadata_json: &str, ticket_json: &str) {
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            dir = %dir.display(),
            error = %e,
            "[printdog_filter] diagnostics dir create failed; skipping"
        );
        return;
    }
    write_best_effort(&dir.join("metadata.json"), metadata_json.as_bytes());
    write_best_effort(&dir.join("ticket.json"), ticket_json.as_bytes());
    tracing::info!(
        dir = %dir.display(),
        metadata_bytes = metadata_json.len(),
        ticket_bytes = ticket_json.len(),
        input_persisted = false,
        "[printdog_filter] job diagnostics metadata captured"
    );
}

/// Write a detailed exception report to `<log_dir>\diagnostics\<uuid>\error.log`.
/// Always written regardless of `retention_days` — an exception must never be
/// silently lost. Best-effort.
pub fn write_exception_log(
    job_uuid: &str,
    err: &FilterError,
    ticket: &ParsedPrintTicket,
    xps_len: usize,
) {
    let dir = diagnostics_dir(job_uuid);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            dir = %dir.display(),
            error = %e,
            "[printdog_filter] exception-log dir create failed"
        );
        return;
    }
    let report = format!(
        "PrintDog filter exception report\n\
         ================================\n\
         timestamp : {ts}\n\
         job_uuid  : {uuid}\n\
         hresult   : {hr:?}\n\
         xps_bytes : {xps}\n\
         ticket    : {ticket:?}\n\
         \n\
         error     : {err}\n\
         \n\
         error (debug):\n{err:#?}\n",
        ts = local_timestamp(),
        uuid = job_uuid,
        hr = err.to_hresult(),
        xps = xps_len,
        ticket = ticket,
        err = err,
    );
    let path = dir.join("error.log");
    match std::fs::write(&path, report) {
        Ok(()) => tracing::error!(
            path = %path.display(),
            "[printdog_filter] exception log written"
        ),
        Err(e) => tracing::warn!(
            path = %path.display(),
            error = %e,
            "[printdog_filter] exception-log write failed"
        ),
    }
}

/// Throttled, synchronous prune of diagnostics + rolling logs older than
/// `retention_days`. No-op when retention is `0` or when a prune already ran
/// within `PRUNE_INTERVAL`. Best-effort.
///
/// Synchronous on purpose: the filter is a DLL loaded inside
/// `PrintFilterPipelineSvc`, and a detached background thread that outlives the
/// print call complicates DLL unload (the scan could still be touching the
/// diagnostics tree when the host tries to free the module). The throttle
/// already keeps the directory scan off all but ~one print per hour, so the
/// hot-path cost is bounded without spawning a thread. With diagnostics off by
/// default (`retention_days = 0`), the common case never reaches the scan.
///
/// Returns `true` when a prune ran on this call.
pub fn prune_log_dir() -> bool {
    let retention_days = config().retention_days;
    if retention_days == 0 || !claim_periodic_prune(Instant::now(), PRUNE_INTERVAL) {
        return false;
    }

    let root = effective_log_dir();
    let started = Instant::now();
    prune_log_dir_in(root, retention_days);
    tracing::debug!(
        root = %root.display(),
        retention_days,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "[printdog_filter] log prune completed"
    );
    true
}

fn claim_periodic_prune(now: Instant, interval: Duration) -> bool {
    static LAST_PRUNE_STARTED: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let mut last = LAST_PRUNE_STARTED
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    claim_periodic_prune_with_state(&mut last, now, interval)
}

fn claim_periodic_prune_with_state(
    last_started: &mut Option<Instant>,
    now: Instant,
    interval: Duration,
) -> bool {
    if last_started
        .map(|last| now.duration_since(last) < interval)
        .unwrap_or(false)
    {
        return false;
    }
    *last_started = Some(now);
    true
}

fn prune_log_dir_in(root: &Path, retention_days: u32) {
    if retention_days == 0 {
        return;
    }
    let Some(cutoff) =
        SystemTime::now().checked_sub(Duration::from_secs(retention_days as u64 * 24 * 60 * 60))
    else {
        return;
    };

    // Rolling logs (`filter-<pid>.<date>.log`) at the directory root.
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_rolling_log = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("filter-") && n.ends_with(".log"))
                .unwrap_or(false);
            if is_rolling_log && path.is_file() && entry_older_than(&entry, cutoff) {
                if let Err(e) = std::fs::remove_file(&path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "[printdog_filter] stale log prune failed"
                    );
                }
            }
        }
    }

    // Per-job diagnostics folders under `diagnostics\`.
    let diagnostics = root.join("diagnostics");
    if let Ok(entries) = std::fs::read_dir(&diagnostics) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && entry_older_than(&entry, cutoff) {
                if let Err(e) = std::fs::remove_dir_all(&path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "[printdog_filter] stale diagnostics prune failed"
                    );
                }
            }
        }
    }
}

/// True if the entry's modified time predates `cutoff`. Entries with an
/// unreadable mtime are treated as fresh (never pruned) to stay safe.
fn entry_older_than(entry: &std::fs::DirEntry, cutoff: SystemTime) -> bool {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .map(|m| m < cutoff)
        .unwrap_or(false)
}

fn write_best_effort(path: &Path, bytes: &[u8]) {
    if let Err(e) = std::fs::write(path, bytes) {
        tracing::warn!(
            path = %path.display(),
            error = %e,
            "[printdog_filter] capture file write failed"
        );
    }
}

/// Local wall-clock time formatted `YYYYMMDD-HHMMSS` via `GetLocalTime`.
/// Used for exception-log timestamps.
pub fn local_timestamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;

    // SAFETY: GetLocalTime takes no arguments and has no failure mode in
    // windows 0.58; it returns the local wall-clock SYSTEMTIME by value.
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_capture_reads_all_fields() {
        let cfg = parse_capture(
            r#"
[capture]
pdf_dir = "D:/PrintDogOut"
log_dir = "D:/PrintDogLogs"
retention_days = 14
log_level = "debug"
"#,
        );
        assert_eq!(cfg.pdf_dir, Some(PathBuf::from("D:/PrintDogOut")));
        assert_eq!(cfg.log_dir, Some(PathBuf::from("D:/PrintDogLogs")));
        assert_eq!(cfg.retention_days, 14);
        assert_eq!(cfg.log_level.as_deref(), Some("debug"));
    }

    #[test]
    fn parse_capture_missing_section_is_default() {
        let cfg = parse_capture("[server]\nport = 8642\n");
        assert!(cfg.pdf_dir.is_none());
        assert!(cfg.log_dir.is_none());
        assert_eq!(cfg.retention_days, DEFAULT_RETENTION_DAYS);
        assert!(cfg.log_level.is_none());
    }

    #[test]
    fn parse_capture_ignores_unrelated_sections() {
        // A real daemon printdog.toml carries many sections the filter does
        // not understand. They must not break the lenient `[capture]` parse.
        let cfg = parse_capture(
            r#"
[server]
host = "127.0.0.1"
port = 8642

[pipe]
enabled = true
name_prefix = '\\.\pipe\printdog\spool'

[capture]
log_dir = "D:/Logs"

[[printers]]
name = "default"
"#,
        );
        assert_eq!(cfg.log_dir, Some(PathBuf::from("D:/Logs")));
        assert!(cfg.pdf_dir.is_none());
    }

    #[test]
    fn parse_capture_empty_dir_strings_are_unset() {
        let cfg = parse_capture("[capture]\npdf_dir = \"\"\nlog_dir = \"   \"\n");
        assert!(cfg.pdf_dir.is_none());
        assert!(cfg.log_dir.is_none());
    }

    #[test]
    fn parse_capture_garbage_degrades_to_default() {
        let cfg = parse_capture("this is not = valid toml [[[");
        assert!(cfg.pdf_dir.is_none());
        assert_eq!(cfg.retention_days, DEFAULT_RETENTION_DAYS);
    }

    #[test]
    fn parse_capture_retention_zero_is_preserved() {
        let cfg = parse_capture("[capture]\nretention_days = 0\n");
        assert_eq!(cfg.retention_days, 0);
    }

    #[test]
    fn programdata_filter_dir_is_under_programdata() {
        let p = programdata_filter_dir();
        assert!(
            p.ends_with("PrintDog\\filter") || p.ends_with("PrintDog/filter"),
            "unexpected fallback dir: {}",
            p.display()
        );
    }

    #[test]
    fn effective_log_dir_falls_back_when_log_dir_unset() {
        let dir = effective_log_dir_for(&CaptureConfig::default());
        assert!(dir.ends_with("PrintDog\\filter") || dir.ends_with("PrintDog/filter"));
    }

    #[test]
    fn effective_log_dir_uses_writable_configured_dir() {
        let tmp = std::env::temp_dir().join(format!("printdog-capture-{}", rand_seed()));
        let cfg = CaptureConfig {
            log_dir: Some(tmp.clone()),
            ..CaptureConfig::default()
        };
        let dir = effective_log_dir_for(&cfg);
        assert_eq!(dir, tmp);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn diagnostics_write_metadata_only() {
        let tmp = std::env::temp_dir().join(format!("printdog-diag-meta-{}", rand_seed()));
        let dir = tmp.join("diagnostics").join("job-1");

        write_diagnostics_in(&dir, r#"{"job_uuid":"job-1"}"#, r#"{"version":1}"#);

        assert!(dir.join("metadata.json").exists());
        assert!(dir.join("ticket.json").exists());
        assert!(!dir.join("input.pdf").exists());
        assert!(!dir.join("input.xps").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prune_log_dir_zero_retention_is_noop() {
        let tmp = std::env::temp_dir().join(format!("printdog-prune0-{}", rand_seed()));
        let diag = tmp.join("diagnostics").join("old-job");
        std::fs::create_dir_all(&diag).unwrap();
        set_old_mtime(&diag, 365);
        prune_log_dir_in(&tmp, 0);
        assert!(diag.exists(), "retention 0 must not prune");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn prune_log_dir_removes_stale_keeps_recent() {
        let tmp = std::env::temp_dir().join(format!("printdog-prune-{}", rand_seed()));
        let diag = tmp.join("diagnostics");
        std::fs::create_dir_all(&diag).unwrap();

        let stale_job = diag.join("stale-job");
        let fresh_job = diag.join("fresh-job");
        std::fs::create_dir_all(&stale_job).unwrap();
        std::fs::create_dir_all(&fresh_job).unwrap();
        set_old_mtime(&stale_job, 30);

        let stale_log = tmp.join("filter-1234.2026-01-01.log");
        let fresh_log = tmp.join("filter-5678.2026-05-20.log");
        std::fs::write(&stale_log, b"old").unwrap();
        std::fs::write(&fresh_log, b"new").unwrap();
        set_old_mtime(&stale_log, 30);

        prune_log_dir_in(&tmp, 7);

        assert!(!stale_job.exists(), "stale diagnostics folder survived");
        assert!(fresh_job.exists(), "fresh diagnostics folder pruned");
        assert!(!stale_log.exists(), "stale log survived");
        assert!(fresh_log.exists(), "fresh log pruned");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn periodic_prune_claim_is_throttled() {
        let interval = Duration::from_secs(60);
        let started = Instant::now();
        let mut last = None;

        assert!(claim_periodic_prune_with_state(
            &mut last, started, interval
        ));
        assert!(!claim_periodic_prune_with_state(
            &mut last,
            started + Duration::from_secs(59),
            interval
        ));
        assert!(claim_periodic_prune_with_state(
            &mut last,
            started + Duration::from_secs(60),
            interval
        ));
    }

    #[test]
    fn local_timestamp_has_expected_shape() {
        let ts = local_timestamp();
        // YYYYMMDD-HHMMSS — 15 chars, hyphen at index 8.
        assert_eq!(ts.len(), 15, "ts = {ts}");
        assert_eq!(&ts[8..9], "-");
        assert!(
            ts.chars()
                .enumerate()
                .all(|(i, c)| i == 8 || c.is_ascii_digit())
        );
    }

    /// Backdate a path's modified time by `days` so prune tests are
    /// deterministic regardless of wall-clock at file-creation time.
    fn set_old_mtime(path: &Path, days: u64) {
        let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        let f = std::fs::OpenOptions::new().write(true).open(path);
        // Directories cannot be opened write on Windows; use the file handle
        // when available, else fall back to the filetime via a child probe.
        if let Ok(f) = f {
            f.set_modified(when).unwrap();
        } else {
            // For directories, stamp via `set_times` on the dir handle is not
            // portable; instead recreate with an old marker file whose parent
            // dir mtime tracks it. Simplest: use `filetime`-free approach by
            // opening the directory through OpenOptions on Windows.
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                let dir = std::fs::OpenOptions::new()
                    .access_mode(0x0100) // FILE_WRITE_ATTRIBUTES
                    .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS
                    .open(path)
                    .expect("open dir for mtime");
                dir.set_modified(when).expect("set dir mtime");
            }
        }
    }

    fn rand_seed() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ (std::process::id() as u64)
    }
}
