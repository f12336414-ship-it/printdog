//! `printdog driver doctor` — health check for the v4 driver setup.
//!
//! Each check produces a [`Diagnostic`] line. Some checks hit the live daemon
//! over REST; others poke local files / Windows pipes / `pnputil` directly so
//! the command stays useful even when the daemon is down. Tests exercise the
//! pure helpers (`load_pipe_config_from_file`, `Report::exit_code`) so the
//! diagnostic logic is verifiable without admin / installed driver state.

use crate::config::{Config as DaemonConfig, PipeConfig};
use anyhow::Result;
use clap::Args;
use reqwest::Client;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// CLI arguments for `printdog driver doctor`.
#[derive(Debug, Args, Default, Clone)]
pub struct DoctorArgs {
    /// Print the report as JSON instead of the human-readable format.
    #[arg(long)]
    pub json: bool,

    /// Windows printer queue name to verify.
    #[arg(long, default_value = "PrintDog V4")]
    pub printer_name: String,
}

/// One diagnostic line in the doctor report.
#[derive(Debug, Clone)]
pub enum Diagnostic {
    Ok(String),
    Fail(String),
    /// Used by checks that intentionally don't apply on the current platform
    /// (e.g. pnputil on non-Windows). Kept on Windows builds too because the
    /// renderer + tests address it generically.
    #[allow(dead_code)]
    Skipped(String),
}

impl Diagnostic {
    fn tag(&self) -> &'static str {
        match self {
            Diagnostic::Ok(_) => "OK",
            Diagnostic::Fail(_) => "FAIL",
            Diagnostic::Skipped(_) => "SKIP",
        }
    }

    fn message(&self) -> &str {
        match self {
            Diagnostic::Ok(m) | Diagnostic::Fail(m) | Diagnostic::Skipped(m) => m,
        }
    }
}

/// Aggregated report across all checks. Owns the exit-code policy so tests
/// can build a synthetic [`Report`] and assert behavior without re-running
/// any of the live checks.
#[derive(Debug, Default, Clone)]
pub struct Report {
    pub items: Vec<Diagnostic>,
}

impl Report {
    pub fn push(&mut self, item: Diagnostic) {
        self.items.push(item);
    }

    pub fn ok_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| matches!(d, Diagnostic::Ok(_)))
            .count()
    }

    pub fn fail_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| matches!(d, Diagnostic::Fail(_)))
            .count()
    }

    pub fn skipped_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| matches!(d, Diagnostic::Skipped(_)))
            .count()
    }

    /// Exit code policy: 0 if no FAIL, 1 otherwise. "skipped" never fails.
    pub fn exit_code(&self) -> i32 {
        if self.fail_count() == 0 { 0 } else { 1 }
    }

    pub fn render_text(&self) -> String {
        let mut buf = String::new();
        buf.push_str("PrintDog Driver Doctor\n");
        buf.push_str("======================\n");
        for item in &self.items {
            buf.push_str(&format!("[{:<4}] {}\n", item.tag(), item.message()));
        }
        buf.push('\n');
        let summary = format!(
            "Summary: {} OK, {} FAIL",
            self.ok_count(),
            self.fail_count()
        );
        buf.push_str(&summary);
        if self.skipped_count() > 0 {
            buf.push_str(&format!(", {} skipped", self.skipped_count()));
        }
        buf.push_str(".\n");
        if self.fail_count() > 0 {
            buf.push_str(
                "Run `pwsh scripts\\v4_dev_install.ps1` to install or repair the driver.\n",
            );
        }
        buf
    }

    pub fn render_json(&self) -> String {
        let items: Vec<_> = self
            .items
            .iter()
            .map(|d| {
                serde_json::json!({
                    "status": d.tag().to_lowercase(),
                    "message": d.message(),
                })
            })
            .collect();
        serde_json::json!({
            "ok": self.ok_count(),
            "fail": self.fail_count(),
            "skipped": self.skipped_count(),
            "items": items,
        })
        .to_string()
    }
}

/// Run the doctor end-to-end: collect diagnostics, print the report, return
/// the exit code (0 on success, 1 on any failure).
pub async fn run(
    client: &Client,
    config: &DaemonConfig,
    base_url: &str,
    config_path: Option<&Path>,
    args: DoctorArgs,
) -> Result<i32> {
    let mut report = Report::default();

    // 1 + 2 — daemon health
    let health = check_daemon_health(client, base_url).await;
    report.push(health.reachable);
    report.push(health.config_sane);

    // 3 — pipe enabled in local config
    report.push(check_pipe_enabled(config, config_path));

    // 4 — pipe actually listening (Windows-only)
    report.push(check_pipe_listening(config).await);

    // 5 — driver INF installed (Windows-only)
    report.push(check_driver_installed().await);

    // 6 — printer registered (Windows-only)
    report.push(check_printer_registered(&args.printer_name).await);

    // 7 — filter DLL present (cross-platform; does best-effort discovery)
    report.push(check_filter_dll());

    // 8 — pdfium.dll present alongside the filter DLL (P2-2 wire-up dep)
    report.push(check_pdfium_dll());

    // 9 — Windows test signing mode. This is advisory for self-signed dev
    // packages: some Server deployments trust the package cert directly and
    // still load the user-mode v4 print driver with testsigning unset.
    report.push(check_testsigning().await);

    // 10 — daemon Windows service is registered and running. Without it the
    // v4 driver is installed but printdog.exe never runs at boot, so any
    // print job stalls on a dead pipe.
    report.push(check_daemon_service().await);

    if args.json {
        println!("{}", report.render_json());
    } else {
        print!("{}", report.render_text());
    }

    Ok(report.exit_code())
}

#[derive(Deserialize, Debug)]
struct HealthBody {
    #[serde(default)]
    print_mode: Option<String>,
    #[serde(default)]
    database: Option<String>,
}

struct HealthResult {
    reachable: Diagnostic,
    config_sane: Diagnostic,
}

async fn check_daemon_health(client: &Client, base_url: &str) -> HealthResult {
    let url = format!("{base_url}/health");
    let response = match client
        .get(&url)
        .timeout(Duration::from_millis(2_000))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            return HealthResult {
                reachable: Diagnostic::Fail(format!("Daemon not reachable at {url}: {err}")),
                config_sane: Diagnostic::Fail(
                    "Daemon config: skipped (daemon not reachable)".to_string(),
                ),
            };
        }
    };

    let status = response.status();
    if !status.is_success() {
        return HealthResult {
            reachable: Diagnostic::Fail(format!("GET {url} returned HTTP {status}")),
            config_sane: Diagnostic::Fail(
                "Daemon config: skipped (non-200 from /health)".to_string(),
            ),
        };
    }

    let body = match response.text().await {
        Ok(b) => b,
        Err(err) => {
            return HealthResult {
                reachable: Diagnostic::Fail(format!("Failed to read /health body: {err}")),
                config_sane: Diagnostic::Fail("Daemon config: no body".to_string()),
            };
        }
    };

    let parsed: HealthBody = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(err) => {
            return HealthResult {
                reachable: Diagnostic::Fail(format!("/health returned invalid JSON: {err}")),
                config_sane: Diagnostic::Fail(
                    "Daemon config: cannot parse /health JSON".to_string(),
                ),
            };
        }
    };

    let reachable = Diagnostic::Ok(format!("Daemon reachable at {base_url}"));
    let config_sane = match (parsed.print_mode.as_deref(), parsed.database.as_deref()) {
        (Some(mode), Some(db)) if !mode.is_empty() && !db.is_empty() => {
            Diagnostic::Ok(format!("Daemon config: print_mode={mode}, database={db}"))
        }
        _ => Diagnostic::Fail("Daemon /health missing print_mode/database fields".to_string()),
    };
    HealthResult {
        reachable,
        config_sane,
    }
}

fn check_pipe_enabled(config: &DaemonConfig, config_path: Option<&Path>) -> Diagnostic {
    // If --config was given, prefer the on-disk file: that's the file users
    // edit, and the daemon may have been started against a different one.
    let pipe = match config_path {
        Some(path) => match load_pipe_config_from_file(path) {
            Ok(p) => p,
            Err(err) => {
                return Diagnostic::Fail(format!(
                    "Cannot read [pipe] from {}: {err}",
                    path.display()
                ));
            }
        },
        None => config.pipe.clone(),
    };

    if pipe.enabled {
        Diagnostic::Ok(format!(
            "[pipe].enabled = true (prefix {})",
            pipe.name_prefix
        ))
    } else {
        Diagnostic::Fail("v4 pipe intake disabled in config".to_string())
    }
}

/// Read `[pipe]` from a TOML config file without going through env-var
/// overrides. Used both by the live check and by unit tests.
pub fn load_pipe_config_from_file(path: &Path) -> Result<PipeConfig> {
    let raw = std::fs::read_to_string(path)?;
    #[derive(Deserialize, Default)]
    struct Wrapper {
        #[serde(default)]
        pipe: Option<PipeConfig>,
    }
    let wrapper: Wrapper = toml::from_str(&raw)?;
    Ok(wrapper.pipe.unwrap_or_default())
}

#[cfg(windows)]
async fn check_pipe_listening(config: &DaemonConfig) -> Diagnostic {
    use tokio::net::windows::named_pipe::ClientOptions;
    use tokio::time::timeout;

    let pipe_name = format!("{}\\v1", config.pipe.name_prefix);
    let connect = async {
        // Loop briefly because a busy pipe can return ERROR_PIPE_BUSY before
        // the next instance is created. We give up if the deadline elapses.
        loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(client) => return Ok::<_, std::io::Error>(client),
                Err(err) => {
                    let raw = err.raw_os_error();
                    // ERROR_FILE_NOT_FOUND = 2, ERROR_PIPE_BUSY = 231.
                    if raw == Some(2) {
                        return Err(err);
                    }
                    if raw == Some(231) {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    };

    match timeout(Duration::from_millis(500), connect).await {
        Ok(Ok(client)) => {
            // Immediately close without writing: the acceptor treats an
            // empty connection as a no-op.
            drop(client);
            Diagnostic::Ok(format!("Named pipe {pipe_name} is listening"))
        }
        Ok(Err(err)) => {
            if err.raw_os_error() == Some(2) {
                Diagnostic::Fail(
                    "pipe not created — daemon not started or [pipe].enabled = false".to_string(),
                )
            } else if err.raw_os_error() == Some(5) {
                Diagnostic::Ok(format!(
                    "Named pipe {pipe_name} exists but denies the current user (expected when daemon runs as SYSTEM with strict ACL)"
                ))
            } else {
                Diagnostic::Fail(format!("pipe connect failed: {err}"))
            }
        }
        Err(_) => Diagnostic::Fail(format!(
            "pipe connect timed out after 500ms (name {pipe_name})"
        )),
    }
}

#[cfg(not(windows))]
async fn check_pipe_listening(_config: &DaemonConfig) -> Diagnostic {
    Diagnostic::Skipped("Named pipe check skipped (Windows only)".to_string())
}

#[cfg(windows)]
async fn check_driver_installed() -> Diagnostic {
    let output = tokio::process::Command::new("pnputil")
        .arg("/enum-drivers")
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => {
            // pnputil writes UTF-16 on some locales; lossy decode handles
            // both UTF-8 and replacement chars without panicking.
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.to_ascii_lowercase().contains("printdog.inf") {
                Diagnostic::Ok("PrintDog.inf installed (pnputil)".to_string())
            } else {
                Diagnostic::Fail(
                    "PrintDog.inf not found via pnputil — driver not installed".to_string(),
                )
            }
        }
        Ok(out) => Diagnostic::Fail(format!(
            "pnputil /enum-drivers exited with status {}",
            out.status
        )),
        Err(err) => Diagnostic::Fail(format!("Failed to run pnputil: {err}")),
    }
}

#[cfg(not(windows))]
async fn check_driver_installed() -> Diagnostic {
    Diagnostic::Skipped("pnputil driver check skipped (Windows only)".to_string())
}

#[cfg(windows)]
async fn check_printer_registered(printer_name: &str) -> Diagnostic {
    let escaped_name = printer_name.replace('\'', "''");
    let command = format!("Get-Printer -Name '{escaped_name}' -ErrorAction Stop | Out-Null");
    let output = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &command])
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => {
            Diagnostic::Ok(format!("Printer \"{printer_name}\" registered"))
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let trimmed = stderr.trim();
            if trimmed.is_empty() {
                Diagnostic::Fail(format!("Printer \"{printer_name}\" not registered"))
            } else {
                Diagnostic::Fail(format!(
                    "Printer \"{printer_name}\" not registered: {trimmed}"
                ))
            }
        }
        Err(err) => Diagnostic::Fail(format!("Failed to run Get-Printer: {err}")),
    }
}

#[cfg(not(windows))]
async fn check_printer_registered(_printer_name: &str) -> Diagnostic {
    Diagnostic::Skipped("Get-Printer check skipped (Windows only)".to_string())
}

fn check_filter_dll() -> Diagnostic {
    let dll_name = if cfg!(windows) {
        "printdog_filter.dll"
    } else {
        // On non-Windows hosts the artifact is still searched by canonical
        // Windows name so cross-compiled output dropped into the tree is
        // discovered. Plain .so/.dylib analogues are intentionally skipped:
        // the v4 filter is only loaded by Windows spooler.
        "printdog_filter.dll"
    };

    for candidate in filter_dll_candidates(dll_name) {
        if candidate.is_file() {
            return Diagnostic::Ok(format!("{dll_name} present at {}", candidate.display()));
        }
    }
    Diagnostic::Fail(format!(
        "{dll_name} not found (looked next to printdog.exe, in driver/, target/release/, target/debug/)"
    ))
}

fn filter_dll_candidates(name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            paths.push(parent.join(name));
            paths.push(parent.join("driver").join(name));
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join("driver").join(name));
        paths.push(cwd.join("target").join("release").join(name));
        paths.push(cwd.join("target").join("debug").join(name));
        paths.push(cwd.join(name));
    }

    // Once the v4 driver is installed via pnputil, files declared in
    // PrintDog.inf [PrintDog.CopyFiles] land here. Both filter DLL and
    // pdfium.dll share this destination (DefaultDestDir = 66000).
    if cfg!(windows) {
        if let Ok(windir) = std::env::var("WINDIR") {
            let installed = PathBuf::from(&windir)
                .join("System32")
                .join("spool")
                .join("drivers")
                .join("x64")
                .join("3")
                .join(name);
            paths.push(installed);

            let driver_store = PathBuf::from(&windir)
                .join("System32")
                .join("DriverStore")
                .join("FileRepository");
            if let Ok(entries) = std::fs::read_dir(driver_store) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let dir_name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                    if path.is_dir() && dir_name.starts_with("printdog.inf_") {
                        paths.push(path.join(name));
                    }
                }
            }
        }
    }

    paths
}

/// Search for `pdfium.dll` next to the filter DLL. Returns OK as soon as
/// any candidate exists.
fn check_pdfium_dll() -> Diagnostic {
    let name = "pdfium.dll";
    for candidate in filter_dll_candidates(name) {
        if candidate.is_file() {
            return Diagnostic::Ok(format!("{name} present at {}", candidate.display()));
        }
    }
    Diagnostic::Fail(format!(
        "{name} not found — fetch it via `pwsh scripts\\fetch_pdfium.ps1` (filter falls back to stub passthrough until present)"
    ))
}

#[cfg(windows)]
async fn check_testsigning() -> Diagnostic {
    // bcdedit returns the active loader entry. We parse stdout (which is
    // UTF-16-LE on most locales) using lossy UTF-16 decode then scan for the
    // testsigning line.
    let output = tokio::process::Command::new("bcdedit")
        .args(["/enum", "{current}"])
        .output()
        .await;

    let bytes = match output {
        Ok(out) if out.status.success() => out.stdout,
        Ok(out) => {
            // bcdedit returns non-zero without admin; the stderr message is
            // localized but typically contains an elevation hint. Treat
            // anything non-success as Skipped rather than Fail so a plain
            // user running `printdog driver doctor` doesn't see a confusing
            // 7+ failures report just because they're not elevated.
            let stderr = decode_bcdedit_output(&out.stderr);
            return Diagnostic::Skipped(format!(
                "testsigning check skipped (bcdedit exited {} — likely needs admin: {})",
                out.status,
                stderr.lines().next().unwrap_or("").trim()
            ));
        }
        Err(err) => {
            return Diagnostic::Fail(format!("Failed to run bcdedit: {err}"));
        }
    };

    let text = decode_bcdedit_output(&bytes);
    evaluate_testsigning_state(parse_testsigning_state(&text))
}

#[cfg(not(windows))]
async fn check_testsigning() -> Diagnostic {
    Diagnostic::Skipped("testsigning check skipped (Windows only)".to_string())
}

#[cfg(windows)]
async fn check_daemon_service() -> Diagnostic {
    // Win32_Service reports State / StartMode / PathName with English enum
    // values regardless of OS locale, so there is no locale parsing here.
    // Reading service metadata over CIM does not require elevation.
    let script = "$ErrorActionPreference='SilentlyContinue'; \
$svc = Get-CimInstance Win32_Service -Filter 'Name=\"PrintDog\"'; \
if ($null -eq $svc) { 'NOTFOUND' } \
else { 'State=' + $svc.State; 'StartMode=' + $svc.StartMode; 'PathName=' + $svc.PathName }";

    let output = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .await;

    let bytes = match output {
        Ok(out) if out.status.success() => out.stdout,
        Ok(out) => {
            let stderr = decode_bcdedit_output(&out.stderr);
            return Diagnostic::Fail(format!(
                "Failed to query the PrintDog service: powershell exited {} ({})",
                out.status,
                stderr.lines().next().unwrap_or("").trim()
            ));
        }
        Err(err) => {
            return Diagnostic::Fail(format!("Failed to run powershell for service query: {err}"));
        }
    };

    let text = decode_bcdedit_output(&bytes);
    let parsed = parse_service_query(&text);
    evaluate_daemon_service(&parsed)
}

#[cfg(not(windows))]
async fn check_daemon_service() -> Diagnostic {
    Diagnostic::Skipped("Windows service check skipped (Windows only)".to_string())
}

/// Fields we care about from `Get-CimInstance Win32_Service`. `found` is
/// false when the query returned the `NOTFOUND` sentinel; the rest are
/// Optional so a partial / malformed query still parses without panicking.
#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonServiceStatus {
    found: bool,
    state: Option<String>,
    start_mode: Option<String>,
    path_name: Option<String>,
}

fn parse_service_query(text: &str) -> DaemonServiceStatus {
    let mut out = DaemonServiceStatus::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.eq_ignore_ascii_case("NOTFOUND") {
            return DaemonServiceStatus::default(); // found = false
        }
        if let Some(rest) = line.strip_prefix("State=") {
            out.found = true;
            out.state = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("StartMode=") {
            out.found = true;
            out.start_mode = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("PathName=") {
            out.found = true;
            out.path_name = Some(rest.trim().to_string());
        }
    }
    out
}

fn evaluate_daemon_service(parsed: &DaemonServiceStatus) -> Diagnostic {
    if !parsed.found {
        return Diagnostic::Fail(
            "Windows service \"PrintDog\" not installed — run `printdog service install` (or `pwsh scripts\\v4_dev_install.ps1`)"
                .to_string(),
        );
    }

    // binPath sanity: guard against a name collision with another product
    // that happens to register a service called "PrintDog".
    let path = parsed.path_name.as_deref().unwrap_or("");
    if !path.is_empty() && !path.to_ascii_lowercase().contains("printdog.exe") {
        return Diagnostic::Fail(format!(
            "Windows service \"PrintDog\" binPath = '{path}' does not point at printdog.exe — reinstall with `printdog service install`"
        ));
    }

    // Win32_Service.State is English regardless of locale: "Running",
    // "Stopped", "Start Pending", etc. Running is healthy; the *Pending
    // states are transitional (OK with a hint); anything else is a fail.
    let state = parsed.state.as_deref().unwrap_or("").trim();
    let state_lower = state.to_ascii_lowercase();
    let running = state_lower == "running";
    let pending = state_lower.contains("pending");
    if !running && !pending {
        let shown = if state.is_empty() { "unknown" } else { state };
        return Diagnostic::Fail(format!(
            "Windows service \"PrintDog\" state = {shown} (expected Running) — start it with `printdog service start`"
        ));
    }

    // StartMode must be Auto, otherwise the daemon won't launch at boot and
    // the v4 pipe stays dead until someone starts the service by hand.
    if let Some(start_mode) = parsed.start_mode.as_deref().map(str::trim) {
        if !start_mode.eq_ignore_ascii_case("auto") {
            return Diagnostic::Fail(format!(
                "Windows service \"PrintDog\" start type = {start_mode} (expected Auto) — it won't launch at boot; reinstall with `printdog service install`"
            ));
        }
    }

    let mut summary = format!("Windows service \"PrintDog\" registered, state = {state}");
    if let Some(start_mode) = parsed.start_mode.as_deref() {
        summary.push_str(&format!(", start type = {start_mode}"));
    }
    if pending {
        summary.push_str(" (transitional)");
    }
    Diagnostic::Ok(summary)
}

/// Decode bcdedit output: it's typically UTF-16-LE with a BOM, but
/// short-locale Windows installs sometimes return MBCS. Try UTF-16 first;
/// fall back to UTF-8 lossy.
fn decode_bcdedit_output(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 4 && bytes.iter().take(40).filter(|b| **b == 0).count() > 4 {
        // Heuristic: many embedded NULs suggest UTF-16 without BOM.
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Parse bcdedit output for the `testsigning` line. Returns:
/// * `Some(true)` if testsigning Yes / On
/// * `Some(false)` if testsigning No / Off
/// * `None` if no testsigning line at all
fn parse_testsigning_state(text: &str) -> Option<bool> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("testsigning") {
            let val = rest.trim();
            return Some(val.starts_with("yes") || val.starts_with("on"));
        }
    }
    None
}

fn evaluate_testsigning_state(state: Option<bool>) -> Diagnostic {
    match state {
        Some(true) => Diagnostic::Ok("Windows test signing mode is ON".to_string()),
        Some(false) => Diagnostic::Skipped(
            "Windows test signing mode is OFF; continuing because the v4 package cert may be trusted directly (print smoke test is authoritative)".to_string(),
        ),
        None => Diagnostic::Skipped(
            "Windows test signing mode is not set; continuing because the v4 package cert may be trusted directly (print smoke test is authoritative)".to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp_toml(contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "printdog-doctor-test-{}.toml",
            uuid::Uuid::new_v4()
        ));
        let mut file = std::fs::File::create(&path).expect("create temp toml");
        file.write_all(contents.as_bytes()).expect("write toml");
        path
    }

    #[test]
    fn load_pipe_config_reads_enabled_flag() {
        let path = write_temp_toml(
            r#"
[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
"#,
        );
        let pipe = load_pipe_config_from_file(&path).expect("parse");
        let _ = std::fs::remove_file(&path);
        assert!(pipe.enabled);
        assert_eq!(pipe.name_prefix, r"\\.\pipe\printdog\spool");
    }

    #[test]
    fn doctor_reports_fail_for_disabled_pipe_in_temp_config() {
        // Build a synthetic Config and on-disk TOML where pipe is disabled.
        let mut config = DaemonConfig::default();
        config.pipe.enabled = true; // the in-memory copy is irrelevant
        let path = write_temp_toml(
            r#"
[pipe]
enabled = false
"#,
        );
        let diag = check_pipe_enabled(&config, Some(&path));
        let _ = std::fs::remove_file(&path);
        match diag {
            Diagnostic::Fail(msg) => assert!(msg.contains("disabled")),
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn report_exit_code_is_one_when_any_failure_present() {
        let mut report = Report::default();
        report.push(Diagnostic::Ok("a".into()));
        report.push(Diagnostic::Skipped("b".into()));
        assert_eq!(report.exit_code(), 0);
        report.push(Diagnostic::Fail("c".into()));
        assert_eq!(report.exit_code(), 1);
        assert_eq!(report.ok_count(), 1);
        assert_eq!(report.fail_count(), 1);
        assert_eq!(report.skipped_count(), 1);
    }

    #[test]
    fn parses_testsigning_yes() {
        let text = "
Windows Boot Loader
-------------------
identifier              {current}
testsigning             Yes
";
        assert_eq!(parse_testsigning_state(text), Some(true));
    }

    #[test]
    fn parses_testsigning_off() {
        let text = "
Windows Boot Loader
-------------------
testsigning             No
";
        assert_eq!(parse_testsigning_state(text), Some(false));
    }

    #[test]
    fn missing_testsigning_returns_none() {
        let text = "
Windows Boot Loader
-------------------
identifier              {current}
";
        assert_eq!(parse_testsigning_state(text), None);
    }

    #[test]
    fn testsigning_off_is_advisory() {
        match evaluate_testsigning_state(Some(false)) {
            Diagnostic::Skipped(msg) => assert!(msg.contains("test signing mode is OFF")),
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    #[test]
    fn decodes_utf16_le_bcdedit_output() {
        let bytes: Vec<u8> = "testsigning             Yes\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let mut with_bom = vec![0xFF, 0xFE];
        with_bom.extend(bytes);
        let decoded = decode_bcdedit_output(&with_bom);
        assert!(decoded.contains("testsigning"));
        assert_eq!(parse_testsigning_state(&decoded), Some(true));
    }

    #[test]
    fn report_text_render_includes_summary_and_remediation_on_failure() {
        let mut report = Report::default();
        report.push(Diagnostic::Ok("Daemon reachable".into()));
        report.push(Diagnostic::Fail(
            "PrintDog.inf not found via pnputil".into(),
        ));
        let text = report.render_text();
        assert!(text.contains("PrintDog Driver Doctor"));
        assert!(text.contains("[OK"));
        assert!(text.contains("[FAIL"));
        assert!(text.contains("Summary: 1 OK, 1 FAIL"));
        assert!(text.contains("v4_dev_install.ps1"));
    }

    #[test]
    fn parses_service_query_running() {
        // The shape `check_daemon_service` feeds the parser: one key=value
        // per line, emitted by the Win32_Service CIM query.
        let text = "State=Running
StartMode=Auto
PathName=\"C:\\printdog\\printdog.exe\" service run --config \"C:\\printdog\\printdog.toml\"
";
        let parsed = parse_service_query(text);
        assert!(parsed.found);
        assert_eq!(parsed.state.as_deref(), Some("Running"));
        assert_eq!(parsed.start_mode.as_deref(), Some("Auto"));
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Ok(msg) => {
                assert!(msg.contains("Running"));
                assert!(msg.contains("Auto"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn parses_service_query_not_installed() {
        let parsed = parse_service_query("NOTFOUND\n");
        assert!(!parsed.found);
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.contains("not installed"));
                assert!(msg.contains("service install"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn service_stopped_is_a_failure() {
        let text =
            "State=Stopped\nStartMode=Auto\nPathName=C:\\printdog\\printdog.exe service run\n";
        let parsed = parse_service_query(text);
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.contains("Stopped"));
                assert!(msg.contains("service start"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn service_pending_state_is_ok() {
        let text = "State=Start Pending\nStartMode=Auto\nPathName=C:\\printdog\\printdog.exe\n";
        let parsed = parse_service_query(text);
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Ok(msg) => assert!(msg.contains("Start Pending")),
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn service_non_auto_start_mode_is_a_failure() {
        let text = "State=Running\nStartMode=Disabled\nPathName=C:\\printdog\\printdog.exe\n";
        let parsed = parse_service_query(text);
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.contains("start type"));
                assert!(msg.to_ascii_lowercase().contains("boot"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_rejects_unknown_binpath() {
        // State is fine but binPath points at something other than our
        // daemon — could be a name collision with another product.
        let text = "State=Running\nStartMode=Auto\nPathName=C:\\Other\\thing.exe\n";
        let parsed = parse_service_query(text);
        match evaluate_daemon_service(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.contains("binPath"));
                assert!(msg.contains("printdog.exe"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }
}
