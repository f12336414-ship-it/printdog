use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub queue: QueueConfig,
    #[serde(default)]
    pub worker: WorkerConfig,
    #[serde(default)]
    pub print: PrintConfig,
    #[serde(default, rename = "ipp", skip_serializing)]
    legacy_ipp: LegacyIppConfig,
    #[serde(default)]
    pub webhook: WebhookConfig,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub maintenance: MaintenanceConfig,
    #[serde(default)]
    pub local_file: LocalFileConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub pipe: PipeConfig,
    #[serde(default)]
    pub printers: Vec<PrinterConfig>,
}

impl Config {
    pub fn resolve_path(path: Option<&Path>) -> Result<PathBuf> {
        let path = path.unwrap_or_else(|| Path::new("printdog.toml"));
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }
        Ok(env::current_dir()
            .context("failed to resolve current directory")?
            .join(path))
    }

    pub fn load(path: Option<&Path>) -> Result<Self> {
        let config_path = Self::resolve_path(path)?;

        let mut config = if config_path.exists() {
            let raw = fs::read_to_string(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?;
            toml::from_str::<Config>(&raw)
                .with_context(|| format!("failed to parse {}", config_path.display()))?
        } else {
            Self::default()
        };

        config.apply_env();
        config.normalize_runtime();
        Ok(config)
    }

    pub fn addr(&self) -> Result<SocketAddr> {
        format!("{}:{}", self.server.host, self.server.port)
            .parse()
            .with_context(|| "invalid server host/port")
    }

    pub fn database_path(&self) -> PathBuf {
        PathBuf::from(&self.database.path)
    }

    pub fn storage_path(&self) -> PathBuf {
        PathBuf::from(&self.storage.path)
    }

    /// The configured `[capture].pdf_dir`, or `None`. When `Some`, the daemon
    /// runs in capture-only mode: pipe PDFs are written straight to this
    /// business directory and marked `completed`, with no internal storage and
    /// no downstream print. `normalize_paths` has already trimmed/emptied it.
    pub fn capture_pdf_dir(&self) -> Option<&str> {
        self.capture.pdf_dir.as_deref()
    }

    fn apply_env(&mut self) {
        if let Ok(value) = env::var("PRINTDOG_HOST") {
            self.server.host = value;
        }
        if let Some(value) = env::var("PRINTDOG_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
        {
            self.server.port = value;
        }
        if let Some(value) = env::var("PRINTDOG_BODY_LIMIT_BYTES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.server.body_limit_bytes = value.max(1);
        }
        let data_dir_was_set = if let Ok(value) = env::var("PRINTDOG_DATA_DIR") {
            self.database.path = PathBuf::from(&value)
                .join("printdog.redb")
                .to_string_lossy()
                .to_string();
            self.storage.path = PathBuf::from(value)
                .join("files")
                .to_string_lossy()
                .to_string();
            true
        } else {
            false
        };
        if let Ok(value) =
            env::var("PRINTDOG_DATABASE_URL").or_else(|_| env::var("PRINTDOG_DATABASE_PATH"))
        {
            if data_dir_was_set {
                tracing::warn!(
                    "PRINTDOG_DATABASE_URL/PRINTDOG_DATABASE_PATH overrides the database path derived from PRINTDOG_DATA_DIR; storage remains under PRINTDOG_DATA_DIR"
                );
            }
            self.database.path = value.trim_start_matches("redb://").to_string();
        }
        if let Ok(value) = env::var("PRINTDOG_STORAGE_DIR") {
            self.storage.path = value;
        }
        if let Ok(value) = env::var("PRINTDOG_API_URL") {
            self.client.api_url = value;
        }
        if let Ok(value) = env::var("PRINTDOG_API_TOKEN") {
            let token = value.trim().to_string();
            if !token.is_empty() {
                self.security.api_token = Some(token.clone());
                self.client.api_token = Some(token);
            }
        }
        if let Ok(value) = env::var("PRINTDOG_REQUIRE_AUTH") {
            self.security.require_auth = parse_bool(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_PRINT_MODE") {
            self.print.mode = value;
        }
        if let Some(value) = env::var("PRINTDOG_DRY_RUN_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.print.dry_run_delay_ms = value;
        }
        if let Ok(value) = env::var("PRINTDOG_PRINT_COMMAND") {
            self.print.command = parse_print_command(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_PRINT_COMMAND_PROGRAM") {
            let command = self
                .print
                .command
                .get_or_insert_with(PrintCommandConfig::empty);
            command.program = value;
        }
        if let Ok(value) = env::var("PRINTDOG_PRINT_COMMAND_ARGS") {
            let command = self
                .print
                .command
                .get_or_insert_with(PrintCommandConfig::empty);
            command.args = parse_print_command_args(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_WORKER_ENABLED") {
            self.worker.enabled = parse_bool(&value);
        }
        if let Some(value) = env::var("PRINTDOG_WORKER_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.worker.poll_interval_ms = value;
        }
        if let Some(value) = env::var("PRINTDOG_MAX_ATTEMPTS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
        {
            self.worker.max_attempts = value.max(1);
        }
        if let Ok(value) = env::var("PRINTDOG_WEBHOOK_URL") {
            self.webhook.url = Some(value);
        }
        if let Ok(value) = env::var("PRINTDOG_WEBHOOK_SIGNING_SECRET") {
            let secret = value.trim().to_string();
            if !secret.is_empty() {
                self.webhook.signing_secret = Some(secret);
            }
        }
        if let Some(value) = env::var("PRINTDOG_WEBHOOK_POLL_INTERVAL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.webhook.poll_interval_ms = value;
        }
        if let Some(value) = env::var("PRINTDOG_WEBHOOK_BATCH_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.webhook.batch_size = value.max(1);
        }
        if let Ok(value) = env::var("PRINTDOG_MAINTENANCE_ENABLED") {
            self.maintenance.enabled = parse_bool(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_LOCAL_FILE_ENABLED") {
            self.local_file.enabled = parse_bool(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_LOCAL_FILE_ALLOWED_ROOTS") {
            self.local_file.allowed_roots = value
                .split(';')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect();
        }
        if let Some(value) = env::var("PRINTDOG_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
        {
            self.maintenance.retention_days = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_NEEDS_ATTENTION_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
        {
            self.maintenance.needs_attention_retention_days = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_CLEANUP_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.maintenance.cleanup_interval_secs = value.max(60);
        }
        if let Some(value) = env::var("PRINTDOG_MAX_INFLIGHT_UPLOADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.limits.max_inflight_uploads = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_MAX_CONCURRENT_PIPE_ACCEPTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.limits.max_concurrent_pipe_accepts = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_MAX_CONCURRENT_JOBS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
        {
            self.limits.max_concurrent_jobs = value.max(1);
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_ENABLED") {
            self.pipe.enabled = parse_bool(&value);
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_NAME_PREFIX") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                self.pipe.name_prefix = trimmed.to_string();
            }
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_TARGET_PRINTER") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                self.pipe.target_printer = trimmed.to_string();
                self.pipe.target_printer_was_set = true;
            }
        } else if let Ok(value) = env::var("PRINTDOG_IPP_TARGET_PRINTER") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                self.pipe.target_printer = trimmed.to_string();
                self.pipe.target_printer_was_set = true;
            }
        }
        if let Some(value) = env::var("PRINTDOG_PIPE_IDLE_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.pipe.idle_timeout_secs = value.max(1);
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_WINDOWS_QUEUE_NAME") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                self.pipe.windows_queue_name = trimmed.to_string();
            }
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_QUEUE_WATCHDOG_ENABLED") {
            self.pipe.queue_watchdog_enabled = parse_bool(&value);
        }
        if let Some(value) = env::var("PRINTDOG_PIPE_QUEUE_WATCHDOG_POLL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.pipe.queue_watchdog_poll_secs = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_PIPE_STALE_QUEUE_HEAD_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.pipe.stale_queue_head_timeout_secs = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_PIPE_MAX_PDF_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            self.pipe.max_pdf_bytes = value.max(1);
        }
        if let Some(value) = env::var("PRINTDOG_PIPE_MAX_TICKET_BYTES")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
        {
            self.pipe.max_ticket_bytes = value.max(1);
        }
        if let Ok(value) = env::var("PRINTDOG_PIPE_RELAX_ACL_FOR_DEV") {
            self.pipe.relax_acl_for_dev = parse_bool(&value);
        }
    }

    pub(crate) fn normalize_runtime(&mut self) {
        if self.database.path.is_empty() {
            self.database.path = "data/printdog.redb".to_string();
        }
        if self.storage.path.is_empty() {
            self.storage.path = "data/files".to_string();
        }
        self.capture.pdf_dir = clean_optional_path(self.capture.pdf_dir.take());
        self.capture.log_dir = clean_optional_path(self.capture.log_dir.take());
        self.pipe.target_printer = clean_required_value(
            std::mem::take(&mut self.pipe.target_printer),
            default_printer_name(),
        );
        self.pipe.windows_queue_name = clean_required_value(
            std::mem::take(&mut self.pipe.windows_queue_name),
            default_windows_queue_name(),
        );
        self.pipe.queue_watchdog_poll_secs = self.pipe.queue_watchdog_poll_secs.max(1);
        self.pipe.stale_queue_head_timeout_secs = self.pipe.stale_queue_head_timeout_secs.max(1);
        if !self.pipe.target_printer_was_set
            && let Some(target) = clean_optional_path(self.legacy_ipp.target_printer.take())
        {
            self.pipe.target_printer = target;
        }
        if self.client.api_url.is_empty() {
            self.client.api_url = format!(
                "http://{}:{}",
                client_api_host(&self.server.host),
                self.server.port
            );
        }
    }
}

fn client_api_host(server_host: &str) -> String {
    let trimmed = server_host.trim();
    match trimmed {
        "0.0.0.0" => "127.0.0.1".to_string(),
        "::" => "[::1]".to_string(),
        value if value.contains(':') && !value.starts_with('[') => format!("[{value}]"),
        value => value.to_string(),
    }
}

fn clean_optional_path(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn clean_required_value(value: String, fallback: String) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback
    } else {
        trimmed.to_string()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            database: DatabaseConfig::default(),
            storage: StorageConfig::default(),
            queue: QueueConfig::default(),
            worker: WorkerConfig::default(),
            print: PrintConfig::default(),
            legacy_ipp: LegacyIppConfig::default(),
            webhook: WebhookConfig::default(),
            security: SecurityConfig::default(),
            maintenance: MaintenanceConfig::default(),
            local_file: LocalFileConfig::default(),
            capture: CaptureConfig::default(),
            client: ClientConfig::default(),
            limits: LimitsConfig::default(),
            pipe: PipeConfig::default(),
            printers: vec![PrinterConfig::default()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_body_limit_bytes")]
    pub body_limit_bytes: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            body_limit_bytes: default_body_limit_bytes(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    #[serde(default = "default_redb_driver")]
    pub driver: String,
    #[serde(default = "default_database_path")]
    pub path: String,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            driver: default_redb_driver(),
            path: default_database_path(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(default = "default_local_driver")]
    pub driver: String,
    #[serde(default = "default_storage_path")]
    pub path: String,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            driver: default_local_driver(),
            path: default_storage_path(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueConfig {
    #[serde(default = "default_redb_driver")]
    pub driver: String,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            driver: default_redb_driver(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_worker_batch_size")]
    pub batch_size: usize,
    #[serde(default = "default_max_attempts")]
    pub max_attempts: i64,
    #[serde(default = "default_processing_timeout_secs")]
    pub processing_timeout_secs: i64,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            poll_interval_ms: default_poll_interval_ms(),
            batch_size: default_worker_batch_size(),
            max_attempts: default_max_attempts(),
            processing_timeout_secs: default_processing_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintConfig {
    #[serde(default = "default_print_mode")]
    pub mode: String,
    #[serde(default)]
    pub command: Option<PrintCommandConfig>,
    #[serde(default = "default_print_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_dry_run_delay_ms")]
    pub dry_run_delay_ms: u64,
}

impl Default for PrintConfig {
    fn default() -> Self {
        Self {
            mode: default_print_mode(),
            command: None,
            timeout_secs: default_print_timeout_secs(),
            dry_run_delay_ms: default_dry_run_delay_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintCommandConfig {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

impl PrintCommandConfig {
    fn empty() -> Self {
        Self {
            program: String::new(),
            args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LegacyIppConfig {
    #[serde(default)]
    target_printer: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub signing_secret: Option<String>,
    #[serde(default = "default_webhook_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_webhook_max_attempts")]
    pub max_attempts: i64,
    #[serde(default = "default_webhook_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_webhook_batch_size")]
    pub batch_size: usize,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            url: None,
            signing_secret: None,
            timeout_secs: default_webhook_timeout_secs(),
            max_attempts: default_webhook_max_attempts(),
            poll_interval_ms: default_webhook_poll_interval_ms(),
            batch_size: default_webhook_batch_size(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    #[serde(default)]
    pub require_auth: bool,
    #[serde(default)]
    pub api_token: Option<String>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            require_auth: false,
            api_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    #[serde(default = "default_api_url")]
    pub api_url: String,
    #[serde(default)]
    pub api_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LocalFileConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_roots: Vec<String>,
}

/// `[capture]` is a config section shared with the print filter (both read the
/// same `config.toml`). The daemon only consumes `pdf_dir`: when set, it runs
/// in capture-only mode — each pipe PDF is written straight to this flat,
/// operator-facing directory and recorded as a `completed` job, with no
/// internal storage copy and no downstream print. `log_dir`, `retention_days`,
/// and `log_level` are parsed here purely so the shared file round-trips
/// without warnings — they configure the filter process, not the daemon, which
/// is why nothing in this crate reads them.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CaptureConfig {
    #[serde(default)]
    pub pdf_dir: Option<String>,
    #[serde(default)]
    pub log_dir: Option<String>,
    #[serde(default)]
    pub retention_days: Option<u32>,
    #[serde(default)]
    pub log_level: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_retention_days")]
    pub retention_days: i64,
    #[serde(default = "default_needs_attention_retention_days")]
    pub needs_attention_retention_days: i64,
    #[serde(default = "default_cleanup_interval_secs")]
    pub cleanup_interval_secs: u64,
    #[serde(default = "default_cleanup_batch_size")]
    pub cleanup_batch_size: usize,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: default_retention_days(),
            needs_attention_retention_days: default_needs_attention_retention_days(),
            cleanup_interval_secs: default_cleanup_interval_secs(),
            cleanup_batch_size: default_cleanup_batch_size(),
        }
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            api_url: default_api_url(),
            api_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    #[serde(default = "default_max_inflight_uploads")]
    pub max_inflight_uploads: usize,
    #[serde(default = "default_max_concurrent_pipe_accepts")]
    pub max_concurrent_pipe_accepts: usize,
    #[serde(default = "default_max_concurrent_jobs")]
    pub max_concurrent_jobs: usize,
    #[serde(default = "default_process_output_capture_bytes")]
    pub process_output_capture_bytes: usize,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_inflight_uploads: default_max_inflight_uploads(),
            max_concurrent_pipe_accepts: default_max_concurrent_pipe_accepts(),
            max_concurrent_jobs: default_max_concurrent_jobs(),
            process_output_capture_bytes: default_process_output_capture_bytes(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PipeConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Backend printer name used for jobs that arrive from the Windows v4
    /// pipe source. Kept source-local so future Linux/CUPS sources can carry
    /// their own routing policy without coupling to Windows driver config.
    #[serde(default = "default_printer_name")]
    pub target_printer: String,
    #[serde(skip)]
    target_printer_was_set: bool,
    #[serde(default = "default_pipe_name_prefix")]
    pub name_prefix: String,
    #[serde(default = "default_pipe_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Windows printer queue served by the v4 virtual printer. This is
    /// separate from `target_printer`, which is PrintDog's backend route.
    #[serde(default = "default_windows_queue_name")]
    pub windows_queue_name: String,
    /// When enabled, the daemon deletes a stale head job from the Windows
    /// queue after it has blocked later jobs beyond the configured timeout.
    #[serde(default = "default_true")]
    pub queue_watchdog_enabled: bool,
    #[serde(default = "default_queue_watchdog_poll_secs")]
    pub queue_watchdog_poll_secs: u64,
    #[serde(default = "default_stale_queue_head_timeout_secs")]
    pub stale_queue_head_timeout_secs: u64,
    #[serde(default = "default_pipe_max_pdf_bytes")]
    pub max_pdf_bytes: u64,
    #[serde(default = "default_pipe_max_ticket_bytes")]
    pub max_ticket_bytes: u32,
    /// When `false` (the default and the production posture), the
    /// acceptor builds an explicit DACL granting access only to
    /// `LocalSystem`, `LocalService`, `BUILTIN\Administrators`, and the
    /// current process token user. This is required for the v4 Render
    /// Filter (which runs as `LocalService` inside
    /// `PrintFilterPipelineSvc.exe`) to connect to the daemon — the
    /// default Windows pipe ACL would lock it out. See risk R5 in
    /// `docs/V4_DRIVER_PLAN.md` and `src/sources/pipe/acl.rs`.
    ///
    /// Set this to `true` to fall back to tokio's default
    /// `ServerOptions::create()` behaviour (creator-only ACL). This is
    /// only useful for local dev workflows where the v4 install path
    /// is not exercised; **do not** ship it enabled to production.
    #[serde(default)]
    pub relax_acl_for_dev: bool,
}

impl Default for PipeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            target_printer: default_printer_name(),
            target_printer_was_set: false,
            name_prefix: default_pipe_name_prefix(),
            idle_timeout_secs: default_pipe_idle_timeout_secs(),
            windows_queue_name: default_windows_queue_name(),
            queue_watchdog_enabled: true,
            queue_watchdog_poll_secs: default_queue_watchdog_poll_secs(),
            stale_queue_head_timeout_secs: default_stale_queue_head_timeout_secs(),
            max_pdf_bytes: default_pipe_max_pdf_bytes(),
            max_ticket_bytes: default_pipe_max_ticket_bytes(),
            relax_acl_for_dev: false,
        }
    }
}

#[derive(Deserialize)]
struct PipeConfigInput {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    target_printer: Option<String>,
    #[serde(default = "default_pipe_name_prefix")]
    name_prefix: String,
    #[serde(default = "default_pipe_idle_timeout_secs")]
    idle_timeout_secs: u64,
    #[serde(default = "default_windows_queue_name")]
    windows_queue_name: String,
    #[serde(default = "default_true")]
    queue_watchdog_enabled: bool,
    #[serde(default = "default_queue_watchdog_poll_secs")]
    queue_watchdog_poll_secs: u64,
    #[serde(default = "default_stale_queue_head_timeout_secs")]
    stale_queue_head_timeout_secs: u64,
    #[serde(default = "default_pipe_max_pdf_bytes")]
    max_pdf_bytes: u64,
    #[serde(default = "default_pipe_max_ticket_bytes")]
    max_ticket_bytes: u32,
    #[serde(default)]
    relax_acl_for_dev: bool,
}

impl<'de> Deserialize<'de> for PipeConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let input = PipeConfigInput::deserialize(deserializer)?;
        let target_printer_was_set = input.target_printer.is_some();
        Ok(Self {
            enabled: input.enabled,
            target_printer: input.target_printer.unwrap_or_else(default_printer_name),
            target_printer_was_set,
            name_prefix: input.name_prefix,
            idle_timeout_secs: input.idle_timeout_secs,
            windows_queue_name: input.windows_queue_name,
            queue_watchdog_enabled: input.queue_watchdog_enabled,
            queue_watchdog_poll_secs: input.queue_watchdog_poll_secs,
            stale_queue_head_timeout_secs: input.stale_queue_head_timeout_secs,
            max_pdf_bytes: input.max_pdf_bytes,
            max_ticket_bytes: input.max_ticket_bytes,
            relax_acl_for_dev: input.relax_acl_for_dev,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterConfig {
    #[serde(default = "default_printer_name")]
    pub name: String,
    #[serde(default = "default_system_driver")]
    pub driver: String,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for PrinterConfig {
    fn default() -> Self {
        Self {
            name: default_printer_name(),
            driver: default_system_driver(),
            uri: None,
            enabled: true,
        }
    }
}

fn parse_bool(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8642
}

fn default_body_limit_bytes() -> usize {
    512 * 1024 * 1024
}

fn default_redb_driver() -> String {
    "redb".to_string()
}

fn default_local_driver() -> String {
    "local".to_string()
}

fn default_database_path() -> String {
    "data/printdog.redb".to_string()
}

fn default_storage_path() -> String {
    "data/files".to_string()
}

fn default_true() -> bool {
    true
}

fn default_poll_interval_ms() -> u64 {
    1_000
}

fn default_worker_batch_size() -> usize {
    16
}

fn default_max_attempts() -> i64 {
    3
}

fn default_processing_timeout_secs() -> i64 {
    300
}

fn default_print_mode() -> String {
    "dry-run".to_string()
}

fn default_print_timeout_secs() -> u64 {
    60
}

fn default_dry_run_delay_ms() -> u64 {
    0
}

fn parse_print_command(value: &str) -> Option<PrintCommandConfig> {
    let mut parts = value.split_whitespace();
    let program = parts.next()?.to_string();
    Some(PrintCommandConfig {
        program,
        args: parts.map(ToOwned::to_owned).collect(),
    })
}

fn parse_print_command_args(value: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(value)
        .unwrap_or_else(|_| value.split_whitespace().map(ToOwned::to_owned).collect())
}

fn default_webhook_timeout_secs() -> u64 {
    10
}

fn default_webhook_max_attempts() -> i64 {
    3
}

fn default_webhook_poll_interval_ms() -> u64 {
    1_000
}

fn default_webhook_batch_size() -> usize {
    16
}

fn default_api_url() -> String {
    String::new()
}

fn default_retention_days() -> i64 {
    30
}

fn default_needs_attention_retention_days() -> i64 {
    default_retention_days()
}

fn default_cleanup_interval_secs() -> u64 {
    3_600
}

fn default_cleanup_batch_size() -> usize {
    100
}

fn default_printer_name() -> String {
    "default".to_string()
}

fn default_system_driver() -> String {
    "system".to_string()
}

fn default_max_inflight_uploads() -> usize {
    32
}

fn default_max_concurrent_pipe_accepts() -> usize {
    16
}

fn default_max_concurrent_jobs() -> usize {
    32
}

fn default_process_output_capture_bytes() -> usize {
    8 * 1024
}

fn default_pipe_name_prefix() -> String {
    r"\\.\pipe\printdog\spool".to_string()
}

fn default_pipe_idle_timeout_secs() -> u64 {
    30
}

fn default_windows_queue_name() -> String {
    "PrintDog V4".to_string()
}

fn default_queue_watchdog_poll_secs() -> u64 {
    5
}

fn default_stale_queue_head_timeout_secs() -> u64 {
    30
}

fn default_pipe_max_pdf_bytes() -> u64 {
    256 * 1024 * 1024
}

fn default_pipe_max_ticket_bytes() -> u32 {
    64 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ipp_target_migrates_when_pipe_target_is_absent() {
        let raw = r#"
[ipp]
target_printer = "BackOfficeHP"

[pipe]
enabled = true
"#;
        let mut config: Config = toml::from_str(raw).unwrap();

        config.normalize_runtime();

        assert_eq!(config.pipe.target_printer, "BackOfficeHP");
    }

    #[test]
    fn explicit_default_pipe_target_is_not_overridden_by_legacy_ipp_target() {
        let raw = r#"
[ipp]
target_printer = "BackOfficeHP"

[pipe]
enabled = true
target_printer = "default"
"#;
        let mut config: Config = toml::from_str(raw).unwrap();

        config.normalize_runtime();

        assert_eq!(config.pipe.target_printer, "default");
    }

    #[test]
    fn pipe_queue_watchdog_defaults_target_printdog_v4() {
        let raw = r#"
[pipe]
enabled = true
"#;
        let mut config: Config = toml::from_str(raw).unwrap();

        config.normalize_runtime();

        assert_eq!(config.pipe.windows_queue_name, "PrintDog V4");
        assert!(config.pipe.queue_watchdog_enabled);
        assert_eq!(config.pipe.queue_watchdog_poll_secs, 5);
        assert_eq!(config.pipe.stale_queue_head_timeout_secs, 30);
    }

    #[test]
    fn pipe_windows_queue_name_is_trimmed_and_not_backend_target() {
        let raw = r#"
[pipe]
enabled = true
target_printer = "default"
windows_queue_name = "  PDFCreator01  "
queue_watchdog_poll_secs = 0
stale_queue_head_timeout_secs = 0
"#;
        let mut config: Config = toml::from_str(raw).unwrap();

        config.normalize_runtime();

        assert_eq!(config.pipe.target_printer, "default");
        assert_eq!(config.pipe.windows_queue_name, "PDFCreator01");
        assert_eq!(config.pipe.queue_watchdog_poll_secs, 1);
        assert_eq!(config.pipe.stale_queue_head_timeout_secs, 1);
    }

    #[test]
    fn client_api_url_uses_loopback_for_unspecified_bind_host() {
        let mut config = Config::default();
        config.server.host = "0.0.0.0".to_string();
        config.client.api_url.clear();
        let port = config.server.port;

        config.normalize_runtime();

        assert_eq!(config.client.api_url, format!("http://127.0.0.1:{port}"));
    }
}
