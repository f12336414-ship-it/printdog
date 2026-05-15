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
    report.push(check_printer_registered().await);

    // 7 — filter DLL present (cross-platform; does best-effort discovery)
    report.push(check_filter_dll());

    // 8 — pdfium.dll present alongside the filter DLL (P2-2 wire-up dep)
    report.push(check_pdfium_dll());

    // 9 — Windows test signing mode (filter is dev-signed; without test
    // signing the OS refuses to load printdog_filter.dll)
    report.push(check_testsigning().await);

    // 10 — daemon scheduled task is registered and ready. Without it the
    // v4 driver is installed but printdog.exe never runs at boot, so any
    // print job stalls on a dead pipe.
    report.push(check_daemon_scheduled_task().await);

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
async fn check_printer_registered() -> Diagnostic {
    let output = tokio::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Printer -Name 'PrintDog V4' -ErrorAction Stop | Out-Null",
        ])
        .output()
        .await;
    match output {
        Ok(out) if out.status.success() => {
            Diagnostic::Ok("Printer \"PrintDog V4\" registered".to_string())
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let trimmed = stderr.trim();
            if trimmed.is_empty() {
                Diagnostic::Fail("Printer \"PrintDog V4\" not registered".to_string())
            } else {
                Diagnostic::Fail(format!("Printer \"PrintDog V4\" not registered: {trimmed}"))
            }
        }
        Err(err) => Diagnostic::Fail(format!("Failed to run Get-Printer: {err}")),
    }
}

#[cfg(not(windows))]
async fn check_printer_registered() -> Diagnostic {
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
    if let Some(state) = parse_testsigning_state(&text) {
        if state {
            Diagnostic::Ok("Windows test signing mode is ON".to_string())
        } else {
            Diagnostic::Fail(
                "Windows test signing mode is OFF — `bcdedit /set testsigning on && reboot`"
                    .to_string(),
            )
        }
    } else {
        // bcdedit prints nothing about testsigning when the value is at
        // default (off). Treat absence as off, which is a fail for v4.
        Diagnostic::Fail(
            "Windows test signing mode not enabled — `bcdedit /set testsigning on && reboot`"
                .to_string(),
        )
    }
}

#[cfg(not(windows))]
async fn check_testsigning() -> Diagnostic {
    Diagnostic::Skipped("testsigning check skipped (Windows only)".to_string())
}

#[cfg(windows)]
async fn check_daemon_scheduled_task() -> Diagnostic {
    // /FO LIST /V gives one key:value per line, which is by far the
    // easiest to parse robustly across locales. We still pay the
    // UTF-16-LE cost on some locales, same as bcdedit.
    let output = tokio::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$OutputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new(); schtasks.exe /Query /TN PrintDog /FO LIST /V",
        ])
        .output()
        .await;

    let bytes = match output {
        Ok(out) if out.status.success() => out.stdout,
        Ok(out) => {
            let stderr = decode_bcdedit_output(&out.stderr);
            let stdout = decode_bcdedit_output(&out.stdout);
            let combined = if stderr.trim().is_empty() {
                stdout
            } else if stdout.trim().is_empty() {
                stderr
            } else {
                format!("{stderr}\n{stdout}")
            };
            if combined.to_ascii_lowercase().contains("access is denied") {
                return Diagnostic::Skipped(
                    "Scheduled task check skipped (schtasks access denied without admin)"
                        .to_string(),
                );
            }
            // Non-zero exit is otherwise the canonical "task not found" signal.
            return Diagnostic::Fail(
                "Scheduled task \"PrintDog\" not registered — run `pwsh scripts\\v4_dev_install.ps1` to register the daemon auto-start task"
                    .to_string(),
            );
        }
        Err(err) => {
            return Diagnostic::Fail(format!("Failed to run schtasks.exe: {err}"));
        }
    };

    let text = decode_bcdedit_output(&bytes);
    let parsed = parse_schtasks_query_list(&text);
    evaluate_daemon_task(&parsed)
}

#[cfg(not(windows))]
async fn check_daemon_scheduled_task() -> Diagnostic {
    Diagnostic::Skipped("Scheduled task check skipped (Windows only)".to_string())
}

/// Fields we care about from `schtasks /Query /FO LIST /V`. Everything is
/// Optional because schtasks output varies by locale and Windows build;
/// the caller decides what's required.
#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonTaskStatus {
    status: Option<String>,
    scheduled_task_state: Option<String>,
    task_to_run: Option<String>,
    last_run_time: Option<String>,
    last_result: Option<String>,
}

fn parse_schtasks_query_list(text: &str) -> DaemonTaskStatus {
    let mut out = DaemonTaskStatus::default();
    for raw in text.lines() {
        let line = raw.trim_start();
        if let Some(rest) = strip_any_field(line, &["Status:", "模式:"]) {
            out.status = Some(rest.to_string());
        } else if let Some(rest) =
            strip_any_field(line, &["Scheduled Task State:", "计划任务状态:"])
        {
            out.scheduled_task_state = Some(rest.to_string());
        } else if let Some(rest) = strip_any_field(line, &["Task To Run:", "要运行的任务:"]) {
            out.task_to_run = Some(rest.to_string());
        } else if let Some(rest) =
            strip_any_field(line, &["Last Run Time:", "上次运行时间:"])
        {
            out.last_run_time = Some(rest.to_string());
        } else if let Some(rest) = strip_any_field(line, &["Last Result:", "上次结果:"]) {
            out.last_result = Some(rest.to_string());
        }
    }
    out
}

fn strip_any_field<'a>(line: &'a str, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| strip_field(line, key))
}

fn strip_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let lower_line = line.to_ascii_lowercase();
    let lower_key = key.to_ascii_lowercase();
    if lower_line.starts_with(&lower_key) {
        Some(line[key.len()..].trim())
    } else {
        None
    }
}

fn evaluate_daemon_task(parsed: &DaemonTaskStatus) -> Diagnostic {
    let status = match parsed.status.as_deref() {
        Some(s) => s,
        None => {
            return Diagnostic::Fail(
                "schtasks output had no Status line — schtasks.exe locale mismatch?".to_string(),
            );
        }
    };

    let status_lower = status.to_ascii_lowercase();
    let task_state = parsed
        .scheduled_task_state
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    if status_lower.contains("disabled")
        || status.contains("已禁用")
        || task_state.contains("disabled")
        || parsed
            .scheduled_task_state
            .as_deref()
            .unwrap_or("")
            .contains("已禁用")
    {
        return Diagnostic::Fail(format!(
            "Scheduled task \"PrintDog\" status = {status} — enable with `schtasks /Change /TN PrintDog /ENABLE`"
        ));
    }
    // "Ready" and "Running" are both healthy. "Queued" means it's about
    // to run; treat as OK with a hint. Anything else (e.g. "Could not
    // start") is a fail.
    if !(status_lower.contains("ready")
        || status_lower.contains("running")
        || status_lower.contains("queued")
        || status.contains("就绪")
        || status.contains("正在运行")
        || status.contains("已排队"))
    {
        return Diagnostic::Fail(format!(
            "Scheduled task \"PrintDog\" status = {status} (expected Ready / Running)"
        ));
    }

    let task_to_run = parsed.task_to_run.as_deref().unwrap_or("");
    let task_lower = task_to_run.to_ascii_lowercase();
    if !(task_lower.contains("printdog.exe") || task_lower.contains("run-printdog.ps1")) {
        return Diagnostic::Fail(format!(
            "Scheduled task \"PrintDog\" Task To Run = '{task_to_run}' does not look like the daemon runner — re-run `pwsh scripts\\v4_dev_install.ps1`"
        ));
    }

    let mut summary = format!("Scheduled task \"PrintDog\" registered, status = {status}");
    if let Some(last) = parsed.last_run_time.as_deref() {
        summary.push_str(&format!(", last_run = {last}"));
    }
    if let Some(result) = parsed.last_result.as_deref() {
        summary.push_str(&format!(", last_result = {result}"));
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
    fn parses_schtasks_query_output_ready() {
        // Realistic /FO LIST /V slice from a freshly v4_dev_install.ps1
        // registered task. Trailing fields like Schedule / Days are
        // intentionally absent — we only need the four we parse.
        let text = "
HostName:                       FOO
TaskName:                       \\PrintDog
Status:                         Ready
Last Run Time:                  5/15/2026 9:00:00 AM
Last Result:                    0
Task To Run:                    powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"C:\\printdog\\run-printdog.ps1\"
Start In:                       C:\\printdog
Run As User:                    SYSTEM
";
        let parsed = parse_schtasks_query_list(text);
        assert_eq!(parsed.status.as_deref(), Some("Ready"));
        assert_eq!(parsed.scheduled_task_state, None);
        assert_eq!(parsed.last_result.as_deref(), Some("0"));
        assert!(
            parsed
                .task_to_run
                .as_deref()
                .unwrap_or("")
                .contains("run-printdog.ps1")
        );
        match evaluate_daemon_task(&parsed) {
            Diagnostic::Ok(msg) => {
                assert!(msg.contains("Ready"));
                assert!(msg.contains("last_run"));
                assert!(msg.contains("last_result = 0"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn parses_schtasks_query_output_disabled() {
        let text = "
TaskName:                       \\PrintDog
Status:                         Disabled
Task To Run:                    powershell.exe -File C:\\printdog\\run-printdog.ps1
";
        let parsed = parse_schtasks_query_list(text);
        assert_eq!(parsed.status.as_deref(), Some("Disabled"));
        match evaluate_daemon_task(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.to_ascii_lowercase().contains("disabled"));
                assert!(msg.contains("/ENABLE"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn parses_schtasks_query_output_running_zh_cn() {
        let text = "
任务名:                             \\PrintDog
模式:                               正在运行
上次运行时间:                       2026-5-16 0:27:09
上次结果:                           267009
要运行的任务:                       powershell.exe -NoProfile -ExecutionPolicy Bypass -File \"C:\\printdog\\run-printdog.ps1\"
计划任务状态:                       已启用
";
        let parsed = parse_schtasks_query_list(text);
        assert_eq!(parsed.status.as_deref(), Some("正在运行"));
        assert_eq!(parsed.scheduled_task_state.as_deref(), Some("已启用"));
        assert_eq!(parsed.last_result.as_deref(), Some("267009"));
        assert!(
            parsed
                .task_to_run
                .as_deref()
                .unwrap_or("")
                .contains("run-printdog.ps1")
        );
        match evaluate_daemon_task(&parsed) {
            Diagnostic::Ok(msg) => {
                assert!(msg.contains("正在运行"));
                assert!(msg.contains("last_result = 267009"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[test]
    fn evaluate_rejects_unknown_task_to_run() {
        // Status is fine but Task To Run points at something other than
        // our runner — could be a name collision with another product.
        let parsed = DaemonTaskStatus {
            status: Some("Ready".into()),
            scheduled_task_state: None,
            task_to_run: Some("C:\\Other\\thing.exe".into()),
            last_run_time: None,
            last_result: None,
        };
        match evaluate_daemon_task(&parsed) {
            Diagnostic::Fail(msg) => {
                assert!(msg.contains("Task To Run"));
                assert!(msg.contains("does not look like the daemon runner"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }
}
