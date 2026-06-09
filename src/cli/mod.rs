use crate::config::Config;
use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand};
use reqwest::multipart::{Form, Part};
use reqwest::{Client, RequestBuilder};
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::path::PathBuf;

pub mod doctor;
pub mod logs;

#[derive(Debug, Parser)]
#[command(name = "printdog")]
#[command(about = "Lightweight async print server and CLI")]
pub struct Cli {
    #[arg(long, global = true, env = "PRINTDOG_CONFIG")]
    pub config: Option<PathBuf>,

    #[arg(long, global = true, env = "PRINTDOG_API_URL")]
    pub api_url: Option<String>,

    #[arg(long, global = true, env = "PRINTDOG_API_TOKEN")]
    pub api_token: Option<String>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Serve,
    Submit {
        file: PathBuf,
        #[arg(long)]
        printer: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        webhook_url: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    SubmitPath {
        path: PathBuf,
        #[arg(long)]
        printer: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        content_type: Option<String>,
        #[arg(long)]
        webhook_url: Option<String>,
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    Jobs {
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Job {
        id: String,
        #[arg(long)]
        events: bool,
    },
    Cancel {
        id: String,
    },
    Retry {
        id: String,
    },
    Printers,
    Health,
    /// V4 driver lifecycle helpers (doctor today; install/uninstall/status in P3).
    Driver(DriverArgs),
    /// Manage the printdog Windows service (install/start/stop/restart/...).
    Service(ServiceArgs),
    /// Query persisted redb logs in a separate CLI process.
    Logs(logs::LogArgs),
}

#[derive(Debug, Args)]
pub struct DriverArgs {
    #[command(subcommand)]
    pub command: DriverCommand,
}

#[derive(Debug, Subcommand)]
pub enum DriverCommand {
    /// Diagnose the v4 driver setup (daemon, pipe, INF, printer, filter DLL).
    Doctor(doctor::DoctorArgs),
    /// Clear stale jobs from a Windows v4 printer queue.
    PurgeQueue(DriverPurgeQueueArgs),
    /// Install the v4 driver (test signing, signtool, pnputil, Add-Printer).
    /// Wraps `scripts/v4_dev_install.ps1`. Requires admin.
    Install(DriverScriptArgs),
    /// Uninstall the v4 driver (Remove-Printer, pnputil /delete-driver).
    /// Wraps `scripts/v4_dev_uninstall.ps1`. Requires admin.
    Uninstall(DriverScriptArgs),
}

#[derive(Debug, clap::Args, Default)]
pub struct DriverScriptArgs {
    /// Extra args forwarded to the underlying PowerShell script (after `--`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub extra: Vec<String>,
}

#[derive(Debug, clap::Args, Default)]
pub struct DriverPurgeQueueArgs {
    /// Windows printer queue name to purge.
    #[arg(long, default_value = "PrintDog V4")]
    pub printer_name: String,

    /// If soft Remove-PrintJob leaves stale rows, stop Spooler and wipe
    /// global *.shd/*.spl spool files. This affects every printer.
    #[arg(long)]
    pub hard_reset_if_needed: bool,

    /// Optional log file path for the purge transcript.
    #[arg(long)]
    pub log_path: Option<PathBuf>,
}

impl DriverPurgeQueueArgs {
    fn to_script_args(&self) -> Vec<String> {
        let mut args = vec!["-PrinterName".to_string(), self.printer_name.clone()];
        if self.hard_reset_if_needed {
            args.push("-HardResetIfNeeded".to_string());
        }
        if let Some(path) = &self.log_path {
            args.push("-LogPath".to_string());
            args.push(path.display().to_string());
        }
        args
    }
}

#[derive(Debug, Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommand,
}

#[derive(Debug, Subcommand, Clone, Copy)]
pub enum ServiceCommand {
    /// SCM entry point — runs the service control dispatcher (used internally).
    #[command(hide = true)]
    Run,
    /// Install the printdog Windows service (autostart, no Spooler dependency).
    Install,
    /// Stop and remove the printdog Windows service.
    Uninstall,
    /// Start the printdog Windows service.
    Start,
    /// Stop the printdog Windows service.
    Stop,
    /// Restart the service — config edits in printdog.toml take effect here.
    Restart,
    /// Show the printdog Windows service state.
    Status,
}

pub async fn run_client(
    config: &Config,
    config_path: Option<&std::path::Path>,
    command: Commands,
) -> Result<()> {
    let command = match command {
        Commands::Logs(args) => return logs::run(config, args).await,
        command => command,
    };
    let base_url = config.client.api_url.trim_end_matches('/').to_string();
    let client = build_client(&base_url)?;

    match command {
        Commands::Serve => unreachable!("serve is handled by main"),
        Commands::Logs(_) => unreachable!("logs is handled before HTTP client setup"),
        Commands::Submit {
            file,
            printer,
            name,
            webhook_url,
            idempotency_key,
        } => {
            submit(
                &client,
                config,
                &base_url,
                file,
                printer,
                name,
                webhook_url,
                idempotency_key,
            )
            .await
        }
        Commands::SubmitPath {
            path,
            printer,
            name,
            content_type,
            webhook_url,
            idempotency_key,
        } => {
            submit_path(
                &client,
                config,
                &base_url,
                path,
                printer,
                name,
                content_type,
                webhook_url,
                idempotency_key,
            )
            .await
        }
        Commands::Jobs { status, limit } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(status) = status {
                query.push(("status", status));
            }
            let response = client
                .get(format!("{base_url}/jobs"))
                .query(&query)
                .apply_auth(&config.client.api_token)
                .send()
                .await?;
            print_response(response).await
        }
        Commands::Job { id, events } => {
            let path = if events {
                format!("{base_url}/jobs/{id}/events")
            } else {
                format!("{base_url}/jobs/{id}")
            };
            let response = client
                .get(path)
                .apply_auth(&config.client.api_token)
                .send()
                .await?;
            print_response(response).await
        }
        Commands::Cancel { id } => {
            let response = client
                .post(format!("{base_url}/jobs/{id}/cancel"))
                .apply_auth(&config.client.api_token)
                .send()
                .await?;
            print_response(response).await
        }
        Commands::Retry { id } => {
            let response = client
                .post(format!("{base_url}/jobs/{id}/retry"))
                .apply_auth(&config.client.api_token)
                .send()
                .await?;
            print_response(response).await
        }
        Commands::Printers => {
            let response = client
                .get(format!("{base_url}/printers"))
                .apply_auth(&config.client.api_token)
                .send()
                .await?;
            print_response(response).await
        }
        Commands::Health => {
            let response = client.get(format!("{base_url}/health")).send().await?;
            print_response(response).await
        }
        Commands::Driver(args) => match args.command {
            DriverCommand::Doctor(doctor_args) => {
                let exit_code =
                    doctor::run(&client, config, &base_url, config_path, doctor_args).await?;
                if exit_code != 0 {
                    std::process::exit(exit_code);
                }
                Ok(())
            }
            DriverCommand::PurgeQueue(args) => {
                let code = run_driver_script("v4_purge_queue.ps1", &args.to_script_args()).await?;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
            DriverCommand::Install(args) => {
                let code = run_driver_script("v4_dev_install.ps1", &args.extra).await?;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
            DriverCommand::Uninstall(args) => {
                let code = run_driver_script("v4_dev_uninstall.ps1", &args.extra).await?;
                if code != 0 {
                    std::process::exit(code);
                }
                Ok(())
            }
        },
        Commands::Service(args) => run_service_command(args, config_path),
    }
}

/// Dispatch a `printdog service <subcommand>`. Service management is a
/// synchronous Windows-only operation; on other platforms it is rejected.
fn run_service_command(args: ServiceArgs, config_path: Option<&std::path::Path>) -> Result<()> {
    #[cfg(windows)]
    {
        crate::service::run_command(args.command, config_path)
    }
    #[cfg(not(windows))]
    {
        let _ = (args, config_path);
        Err(anyhow!(
            "`printdog service` manages a Windows service and is only available on Windows"
        ))
    }
}

/// Locate and execute a v4 dev script (PowerShell) shipped under `scripts/`.
/// Hands stdout/stderr through verbatim and returns the script's exit code.
///
/// Search order for the script:
///   1. `<exe_dir>/scripts/<name>` (dist layout — script bundled next to printdog.exe)
///   2. `<exe_dir>/../scripts/<name>` (cargo target/release relative to repo)
///
/// If `pwsh` is not on PATH, falls back to `powershell` (Windows PowerShell 5.x).
async fn run_driver_script(name: &str, extra: &[String]) -> Result<i32> {
    if !cfg!(windows) {
        return Err(anyhow!(
            "{name} is a PowerShell driver script and only runs on Windows"
        ));
    }

    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()));

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = exe.as_ref() {
        candidates.push(dir.join("scripts").join(name));
        candidates.push(dir.join("..").join("scripts").join(name));
    }

    let script_path = candidates
        .iter()
        .find(|p| p.exists())
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "{name} not found. Looked in:\n  {}",
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n  ")
            )
        })?;

    // Try modern PowerShell 7+ first; fall back to Windows PowerShell 5.x.
    for shell in ["pwsh", "powershell"] {
        let mut cmd = tokio::process::Command::new(shell);
        cmd.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(&script_path);
        if !extra.is_empty() {
            cmd.args(extra);
        }
        match cmd.status().await {
            Ok(status) => return Ok(status.code().unwrap_or(1)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(anyhow!("failed to spawn {shell} for {name}: {err}"));
            }
        }
    }
    Err(anyhow!(
        "neither `pwsh` nor `powershell` is on PATH; install PowerShell to run {name}"
    ))
}

async fn submit_path(
    client: &reqwest::Client,
    config: &Config,
    base_url: &str,
    path: PathBuf,
    printer: String,
    name: Option<String>,
    content_type: Option<String>,
    webhook_url: Option<String>,
    idempotency_key: Option<String>,
) -> Result<()> {
    let body = json!({
        "path": path.to_string_lossy(),
        "printer": printer,
        "name": name,
        "content_type": content_type,
        "webhook_url": webhook_url,
        "idempotency_key": idempotency_key,
    });
    let mut request = client
        .post(format!("{base_url}/jobs/from-path"))
        .json(&body);
    if let Some(key) = body.get("idempotency_key").and_then(|value| value.as_str()) {
        if !key.trim().is_empty() {
            request = request.header("idempotency-key", key);
        }
    }
    request = request.apply_auth(&config.client.api_token);

    let response = request.send().await?;
    print_response(response).await
}

async fn submit(
    client: &reqwest::Client,
    config: &Config,
    base_url: &str,
    file: PathBuf,
    printer: String,
    name: Option<String>,
    webhook_url: Option<String>,
    idempotency_key: Option<String>,
) -> Result<()> {
    let part = Part::file(&file)
        .await
        .with_context(|| format!("failed to open {}", file.display()))?
        .mime_str("application/pdf")?;
    let mut form = Form::new().text("printer", printer).part("file", part);

    if let Some(name) = name {
        form = form.text("name", name);
    }
    if let Some(webhook_url) = webhook_url {
        form = form.text("webhook_url", webhook_url);
    }
    if let Some(key) = idempotency_key.as_deref() {
        form = form.text("idempotency_key", key.to_string());
    }

    let mut request = client.post(format!("{base_url}/jobs")).multipart(form);
    if let Some(key) = idempotency_key {
        request = request.header("idempotency-key", key);
    }
    request = request.apply_auth(&config.client.api_token);

    let response = request.send().await?;
    print_response(response).await
}

trait AuthRequestExt {
    fn apply_auth(self, api_token: &Option<String>) -> Self;
}

impl AuthRequestExt for RequestBuilder {
    fn apply_auth(self, api_token: &Option<String>) -> Self {
        if let Some(token) = api_token
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            self.bearer_auth(token)
        } else {
            self
        }
    }
}

async fn print_response(response: reqwest::Response) -> Result<()> {
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(anyhow!("server returned {status}: {body}"));
    }

    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        print_json(&value)?;
    } else {
        println!("{body}");
    }
    Ok(())
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn build_client(base_url: &str) -> Result<Client> {
    let mut builder = Client::builder();
    if is_loopback_url(base_url) {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

fn is_loopback_url(value: &str) -> bool {
    reqwest::Url::parse(value)
        .ok()
        .and_then(|url| url.host_str().map(ToOwned::to_owned))
        .map(|host| host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_driver_install_and_uninstall() {
        let install =
            Cli::try_parse_from(["printdog", "driver", "install"]).expect("parse install");
        match install.command.expect("subcommand") {
            Commands::Driver(args) => assert!(matches!(args.command, DriverCommand::Install(_))),
            other => panic!("expected Driver(Install), got {other:?}"),
        }
        let uninstall =
            Cli::try_parse_from(["printdog", "driver", "uninstall"]).expect("parse uninstall");
        match uninstall.command.expect("subcommand") {
            Commands::Driver(args) => assert!(matches!(args.command, DriverCommand::Uninstall(_))),
            other => panic!("expected Driver(Uninstall), got {other:?}"),
        }
    }

    #[test]
    fn driver_install_forwards_extra_args() {
        let cli = Cli::try_parse_from([
            "printdog",
            "driver",
            "install",
            "--",
            "-PrinterName",
            "Custom Name",
        ])
        .expect("parse");
        match cli.command.expect("subcommand") {
            Commands::Driver(args) => match args.command {
                DriverCommand::Install(extra_args) => {
                    assert_eq!(
                        extra_args.extra,
                        vec!["-PrinterName".to_string(), "Custom Name".to_string()]
                    );
                }
                other => panic!("expected Install, got {other:?}"),
            },
            other => panic!("expected Driver, got {other:?}"),
        }
    }

    #[test]
    fn parses_driver_doctor_subcommand() {
        let cli = Cli::try_parse_from(["printdog", "driver", "doctor"]).expect("parse");
        match cli.command.expect("subcommand") {
            Commands::Driver(args) => match args.command {
                DriverCommand::Install(_) | DriverCommand::Uninstall(_) => {
                    panic!("expected Doctor, got install/uninstall");
                }
                DriverCommand::PurgeQueue(_) => panic!("expected Doctor, got purge-queue"),
                DriverCommand::Doctor(doctor_args) => {
                    assert!(!doctor_args.json);
                    assert_eq!(doctor_args.printer_name, "PrintDog V4");
                }
            },
            other => panic!("expected Driver(Doctor), got {other:?}"),
        }
    }

    #[test]
    fn parses_driver_doctor_with_json_flag() {
        let cli = Cli::try_parse_from(["printdog", "driver", "doctor", "--json"]).expect("parse");
        match cli.command.expect("subcommand") {
            Commands::Driver(args) => match args.command {
                DriverCommand::Install(_) | DriverCommand::Uninstall(_) => {
                    panic!("expected Doctor, got install/uninstall");
                }
                DriverCommand::PurgeQueue(_) => panic!("expected Doctor, got purge-queue"),
                DriverCommand::Doctor(doctor_args) => assert!(doctor_args.json),
            },
            other => panic!("expected Driver(Doctor), got {other:?}"),
        }
    }

    #[test]
    fn parses_driver_doctor_with_custom_printer_name() {
        let cli = Cli::try_parse_from([
            "printdog",
            "driver",
            "doctor",
            "--printer-name",
            "PDFCreator01",
        ])
        .expect("parse");
        match cli.command.expect("subcommand") {
            Commands::Driver(args) => match args.command {
                DriverCommand::Install(_) | DriverCommand::Uninstall(_) => {
                    panic!("expected Doctor, got install/uninstall");
                }
                DriverCommand::PurgeQueue(_) => panic!("expected Doctor, got purge-queue"),
                DriverCommand::Doctor(doctor_args) => {
                    assert_eq!(doctor_args.printer_name, "PDFCreator01");
                }
            },
            other => panic!("expected Driver(Doctor), got {other:?}"),
        }
    }

    #[test]
    fn parses_driver_purge_queue_subcommand() {
        let cli = Cli::try_parse_from([
            "printdog",
            "driver",
            "purge-queue",
            "--printer-name",
            "PDFCreator01",
            "--hard-reset-if-needed",
            "--log-path",
            "C:\\printdog\\logs\\purge.log",
        ])
        .expect("parse");
        match cli.command.expect("subcommand") {
            Commands::Driver(args) => match args.command {
                DriverCommand::PurgeQueue(purge_args) => {
                    assert_eq!(purge_args.printer_name, "PDFCreator01");
                    assert!(purge_args.hard_reset_if_needed);
                    assert_eq!(
                        purge_args.to_script_args(),
                        vec![
                            "-PrinterName".to_string(),
                            "PDFCreator01".to_string(),
                            "-HardResetIfNeeded".to_string(),
                            "-LogPath".to_string(),
                            "C:\\printdog\\logs\\purge.log".to_string()
                        ]
                    );
                }
                other => panic!("expected PurgeQueue, got {other:?}"),
            },
            other => panic!("expected Driver(PurgeQueue), got {other:?}"),
        }
    }

    #[test]
    fn existing_health_subcommand_still_parses() {
        let cli = Cli::try_parse_from(["printdog", "health"]).expect("parse");
        assert!(matches!(cli.command, Some(Commands::Health)));
    }

    #[test]
    fn parses_logs_subcommand() {
        let cli = Cli::try_parse_from([
            "printdog", "logs", "--source", "filter", "--limit", "50", "--q", "job_1", "--json",
        ])
        .expect("parse logs");
        match cli.command.expect("subcommand") {
            Commands::Logs(args) => {
                assert_eq!(args.source, "filter");
                assert_eq!(args.limit, 50);
                assert_eq!(args.query.as_deref(), Some("job_1"));
                assert!(args.json);
            }
            other => panic!("expected Logs, got {other:?}"),
        }
    }

    #[test]
    fn parses_service_subcommands() {
        let install =
            Cli::try_parse_from(["printdog", "service", "install"]).expect("parse install");
        match install.command.expect("subcommand") {
            Commands::Service(args) => assert!(matches!(args.command, ServiceCommand::Install)),
            other => panic!("expected Service(Install), got {other:?}"),
        }
        let restart =
            Cli::try_parse_from(["printdog", "service", "restart"]).expect("parse restart");
        match restart.command.expect("subcommand") {
            Commands::Service(args) => assert!(matches!(args.command, ServiceCommand::Restart)),
            other => panic!("expected Service(Restart), got {other:?}"),
        }
    }
}
