//! Windows service integration for printdog.
//!
//! `service run` is the SCM entry point: it hands the process to the Windows
//! Service Control Manager dispatcher, reports lifecycle state, and runs the
//! print server under a manually-built tokio runtime. The install / uninstall
//! / start / stop / restart / status helpers wrap the SCM so the daemon runs
//! as a real Windows service (autostart, crash-restart, no Spooler SCM dependency)
//! instead of a Scheduled Task.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli::ServiceCommand;

/// Service key name — also the legacy Scheduled Task name, kept identical so
/// `printdog driver doctor` and operators have one name to remember.
pub const SERVICE_NAME: &str = "PrintDog";
const SERVICE_DISPLAY_NAME: &str = "PrintDog Print Server";
const SERVICE_DESCRIPTION: &str =
    "printdog async print server — accepts spool jobs over the v4 named pipe and prints them.";
const SERVICE_TYPE: ServiceType = ServiceType::OWN_PROCESS;
const SERVICE_LOG_FILE: &str = "printdog-service.log";
const SERVICE_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
const SERVICE_LOG_MAX_FILES: usize = 3;
const SERVICE_LOG_MAX_LINE_BYTES: usize = 8 * 1024;

/// Hard cap on graceful shutdown. The SCM is given a slightly larger wait
/// hint so it does not declare the stop hung before the drain deadline fires.
const STOP_WAIT: Duration = Duration::from_secs(25);

// --------------------------------------------------------------------------
// `printdog service <subcommand>` dispatch
// --------------------------------------------------------------------------

/// Run a `printdog service` management subcommand. `ServiceCommand::Run` is the
/// SCM entry point and is dispatched by `main()` before the tokio runtime is
/// built, so it never reaches here.
pub fn run_command(command: ServiceCommand, config_path: Option<&Path>) -> Result<()> {
    match command {
        ServiceCommand::Run => Err(anyhow!(
            "`printdog service run` is the SCM entry point and is dispatched by main()"
        )),
        ServiceCommand::Install => install(config_path),
        ServiceCommand::Uninstall => uninstall(),
        ServiceCommand::Start => start_service(),
        ServiceCommand::Stop => stop_service(),
        ServiceCommand::Restart => restart_service(),
        ServiceCommand::Status => query_status(),
    }
}

// --------------------------------------------------------------------------
// SCM entry point (`service run`)
// --------------------------------------------------------------------------

/// Hand the process to the SCM dispatcher. Blocks until the service stops.
pub fn run_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
        .context("failed to start the Windows service control dispatcher")?;
    Ok(())
}

define_windows_service!(ffi_service_main, service_main);

/// Service entry point invoked by the SCM on a background thread. There is no
/// console here, so all output goes to the rolling log file.
fn service_main(_arguments: Vec<OsString>) {
    if let Err(err) = run_service() {
        write_service_exception_log(&err);
        tracing::error!(error = %err, "printdog service exited with error");
    }
}

/// Shared state between the SCM control handler and the service body.
struct ServiceShared {
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    status_handle: OnceLock<ServiceStatusHandle>,
}

impl Default for ServiceShared {
    fn default() -> Self {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Self {
            shutdown_tx,
            shutdown_rx,
            status_handle: OnceLock::new(),
        }
    }
}

fn run_service() -> Result<()> {
    init_service_logging();

    // The service is launched with `... service run --config <abs path>`.
    // Pin the working directory to the config's parent so relative paths in
    // printdog.toml (data/, logs/) resolve against the install dir rather
    // than C:\Windows\system32 (the SCM default).
    let config_path = config_path_from_args();
    if let Some(dir) = config_path
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
    {
        let _ = std::env::set_current_dir(dir);
    }

    let shared = Arc::new(ServiceShared::default());

    // The control handler signals shutdown and reports StopPending promptly so
    // the SCM knows the stop is in progress while the server drains.
    let handler_shared = shared.clone();
    let event_handler = move |control_event| -> ServiceControlHandlerResult {
        match control_event {
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            ServiceControl::Stop | ServiceControl::Shutdown => {
                if let Some(handle) = handler_shared.status_handle.get() {
                    let _ = handle.set_service_status(make_status(
                        ServiceState::StopPending,
                        ServiceControlAccept::empty(),
                        STOP_WAIT,
                    ));
                }
                let _ = handler_shared.shutdown_tx.send(true);
                ServiceControlHandlerResult::NoError
            }
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };

    let status_handle = service_control_handler::register(SERVICE_NAME, event_handler)
        .context("failed to register the service control handler")?;
    let _ = shared.status_handle.set(status_handle);

    status_handle
        .set_service_status(make_status(
            ServiceState::StartPending,
            ServiceControlAccept::empty(),
            Duration::from_secs(30),
        ))
        .context("failed to report StartPending")?;

    let result = run_server(
        config_path.as_deref(),
        status_handle,
        shared.shutdown_rx.clone(),
    );

    let exit_code = if result.is_ok() {
        ServiceExitCode::Win32(0)
    } else {
        ServiceExitCode::ServiceSpecific(1)
    };
    let _ = status_handle.set_service_status(ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code,
        checkpoint: 0,
        wait_hint: Duration::default(),
        process_id: None,
    });
    result
}

/// Load config, build the tokio runtime, and run the print server until the
/// SCM requests a stop.
fn run_server(
    config_path: Option<&Path>,
    status_handle: ServiceStatusHandle,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let resolved_config_path = crate::config::Config::resolve_path(config_path)
        .context("failed to resolve the printdog config path")?;
    let config = crate::config::Config::load(Some(&resolved_config_path))
        .context("failed to load the printdog config")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build the tokio runtime")?;

    let shutdown = {
        let mut shutdown_rx = shutdown_rx;
        async move {
            let _ = shutdown_rx.wait_for(|stop| *stop).await;
        }
    };
    let on_ready = move || {
        let _ = status_handle.set_service_status(make_status(
            ServiceState::Running,
            ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            Duration::default(),
        ));
        tracing::info!("printdog service is running");
    };

    runtime.block_on(crate::serve(
        config,
        resolved_config_path,
        shutdown,
        on_ready,
    ))
}

/// Recover the `--config` value from the process command line. The service is
/// launched as `... service run --config <path>`; re-parsing argv avoids
/// threading state across the SCM FFI boundary.
fn config_path_from_args() -> Option<PathBuf> {
    let mut args = std::env::args_os();
    while let Some(arg) = args.next() {
        if arg == OsStr::new("--config") {
            return args.next().map(PathBuf::from);
        }
        if let Some(rest) = arg.to_str().and_then(|s| s.strip_prefix("--config=")) {
            return Some(PathBuf::from(rest));
        }
    }
    None
}

/// The service has no console. Keep normal tracing out of the database so the
/// print server stays memory-stable. WARN/ERROR go to a tiny rolling file log.
fn init_service_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("printdog=info,tower_http=info"));
    let file_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_writer(ServiceLogMakeWriter::new(service_log_sink()))
        .with_filter(LevelFilter::WARN);
    let _ = tracing_subscriber::registry()
        .with(file_layer)
        .with(filter)
        .try_init();
}

fn write_service_exception_log(err: &anyhow::Error) {
    let mut writer = BoundedLogWriter::new(service_log_sink(), SERVICE_LOG_MAX_LINE_BYTES);
    let _ = writeln!(
        writer,
        "{} ERROR printdog service exited with error: {err:#}",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    let _ = writer.flush();
}

fn service_log_sink() -> Arc<RollingLogSink> {
    Arc::new(RollingLogSink::new(
        service_log_dir(),
        SERVICE_LOG_FILE,
        SERVICE_LOG_MAX_BYTES,
        SERVICE_LOG_MAX_FILES,
    ))
}

fn service_log_dir() -> PathBuf {
    let log_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("logs")))
        .unwrap_or_else(|| PathBuf::from("logs"));
    log_dir
}

#[derive(Clone)]
struct ServiceLogMakeWriter {
    sink: Arc<RollingLogSink>,
}

impl ServiceLogMakeWriter {
    fn new(sink: Arc<RollingLogSink>) -> Self {
        Self { sink }
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for ServiceLogMakeWriter {
    type Writer = BoundedLogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        BoundedLogWriter::new(self.sink.clone(), SERVICE_LOG_MAX_LINE_BYTES)
    }
}

struct BoundedLogWriter {
    sink: Arc<RollingLogSink>,
    buf: Vec<u8>,
    max_line_bytes: usize,
    truncated: bool,
    finished: bool,
}

impl BoundedLogWriter {
    fn new(sink: Arc<RollingLogSink>, max_line_bytes: usize) -> Self {
        Self {
            sink,
            buf: Vec::with_capacity(max_line_bytes.min(1024)),
            max_line_bytes,
            truncated: false,
            finished: false,
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.truncated {
            const SUFFIX: &[u8] = b"...<truncated>\n";
            if self.max_line_bytes >= SUFFIX.len() {
                let keep = self.max_line_bytes - SUFFIX.len();
                self.buf.truncate(self.buf.len().min(keep));
                self.buf.extend_from_slice(SUFFIX);
            }
        }
        if !self.buf.ends_with(b"\n") {
            if self.buf.len() < self.max_line_bytes {
                self.buf.push(b'\n');
            } else if let Some(last) = self.buf.last_mut() {
                *last = b'\n';
            }
        }
        self.sink.write_line(&self.buf)
    }
}

impl Write for BoundedLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let remaining = self.max_line_bytes.saturating_sub(self.buf.len());
        if remaining > 0 {
            let take = remaining.min(buf.len());
            self.buf.extend_from_slice(&buf[..take]);
        }
        if buf.len() > remaining {
            self.truncated = true;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.finish()
    }
}

impl Drop for BoundedLogWriter {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

struct RollingLogSink {
    dir: PathBuf,
    file_name: &'static str,
    max_file_bytes: u64,
    max_files: usize,
    lock: Mutex<()>,
}

impl RollingLogSink {
    fn new(dir: PathBuf, file_name: &'static str, max_file_bytes: u64, max_files: usize) -> Self {
        Self {
            dir,
            file_name,
            max_file_bytes: max_file_bytes.max(1),
            max_files: max_files.max(1),
            lock: Mutex::new(()),
        }
    }

    fn write_line(&self, line: &[u8]) -> io::Result<()> {
        let _guard = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("service log lock poisoned"))?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.current_path();
        let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len > 0 && len.saturating_add(line.len() as u64) > self.max_file_bytes {
            self.rotate()?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.current_path())?;
        file.write_all(line)?;
        file.flush()
    }

    fn rotate(&self) -> io::Result<()> {
        let archive_count = self.max_files.saturating_sub(1);
        if archive_count == 0 {
            let _ = std::fs::remove_file(self.current_path());
            return Ok(());
        }
        let _ = std::fs::remove_file(self.archive_path(archive_count));
        for index in (1..archive_count).rev() {
            let from = self.archive_path(index);
            let to = self.archive_path(index + 1);
            if from.exists() {
                let _ = std::fs::rename(from, to);
            }
        }
        let current = self.current_path();
        if current.exists() {
            let _ = std::fs::rename(current, self.archive_path(1));
        }
        Ok(())
    }

    fn current_path(&self) -> PathBuf {
        self.dir.join(self.file_name)
    }

    fn archive_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{}", self.file_name, index))
    }
}

fn make_status(
    current_state: ServiceState,
    controls_accepted: ServiceControlAccept,
    wait_hint: Duration,
) -> ServiceStatus {
    ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state,
        controls_accepted,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint,
        process_id: None,
    }
}

// --------------------------------------------------------------------------
// Service management (install / uninstall / start / stop / restart / status)
// --------------------------------------------------------------------------

fn install(config_path: Option<&Path>) -> Result<()> {
    let exe = std::env::current_exe().context("failed to locate printdog.exe")?;
    let config = resolve_config_path(config_path, &exe);

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("failed to open the Service Control Manager (run as Administrator)")?;

    // Re-running the installer should pick up a new binary / config path, so
    // drop any prior installation before recreating the service.
    remove_existing_service(&manager)?;

    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(SERVICE_DISPLAY_NAME),
        service_type: SERVICE_TYPE,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments: vec![
            OsString::from("service"),
            OsString::from("run"),
            OsString::from("--config"),
            config.clone().into_os_string(),
        ],
        // No SCM dependency on Spooler. Why: `Stop-Service Spooler -Force`
        // (used by v4_full_e2e §0.5 to clear stuck spool files) cascades to
        // dependent services as a clean stop — bypassing update_failure_actions
        // — so a dependency here turns "bounce the spooler" into "kill
        // printdog". The daemon still tolerates Spooler being down at startup
        // (named pipe creation does not require it).
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };

    // `SERVICE_CONFIG_FAILURE_ACTIONS` is configured immediately after
    // creation. The windows-service example requests a broader access mask
    // here than CHANGE_CONFIG alone; on real Windows hosts the narrower mask
    // can yield ERROR_ACCESS_DENIED when calling `ChangeServiceConfig2W` for
    // failure actions even though description updates succeed.
    let service_access = ServiceAccess::QUERY_CONFIG
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::START
        | ServiceAccess::DELETE;
    let service = manager
        .create_service(&info, service_access)
        .context("failed to create the PrintDog service")?;
    service
        .set_description(SERVICE_DESCRIPTION)
        .context("failed to set the service description")?;
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86_400)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(5),
                },
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(15),
                },
                ServiceAction {
                    action_type: ServiceActionType::Restart,
                    delay: Duration::from_secs(60),
                },
            ]),
        })
        .context("failed to configure service crash-restart actions")?;

    println!(
        "Service \"{SERVICE_NAME}\" installed (autostart, no Spooler dependency).\n  config: {}",
        config.display()
    );
    Ok(())
}

fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("failed to open the Service Control Manager (run as Administrator)")?;
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => service,
        Err(_) => {
            println!("Service \"{SERVICE_NAME}\" is not installed; nothing to do.");
            return Ok(());
        }
    };
    stop_if_running(&service);
    service
        .delete()
        .context("failed to delete the PrintDog service")?;
    println!("Service \"{SERVICE_NAME}\" uninstalled.");
    Ok(())
}

fn start_service() -> Result<()> {
    let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?;
    if service.query_status()?.current_state == ServiceState::Running {
        println!("Service \"{SERVICE_NAME}\" is already running.");
        return Ok(());
    }
    service
        .start(&[] as &[&OsStr])
        .context("failed to start the PrintDog service")?;
    wait_for_state(&service, ServiceState::Running, Duration::from_secs(30));
    report_state(&service)
}

fn stop_service() -> Result<()> {
    let service = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?;
    if service.query_status()?.current_state == ServiceState::Stopped {
        println!("Service \"{SERVICE_NAME}\" is already stopped.");
        return Ok(());
    }
    stop_if_running(&service);
    report_state(&service)
}

fn restart_service() -> Result<()> {
    let service =
        open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::START | ServiceAccess::STOP)?;
    stop_if_running(&service);
    service
        .start(&[] as &[&OsStr])
        .context("failed to start the PrintDog service")?;
    wait_for_state(&service, ServiceState::Running, Duration::from_secs(30));
    report_state(&service)
}

fn query_status() -> Result<()> {
    match open_service(ServiceAccess::QUERY_STATUS) {
        Ok(service) => report_state(&service),
        Err(_) => {
            println!("Service \"{SERVICE_NAME}\": not installed");
            Ok(())
        }
    }
}

/// Open the SCM and the PrintDog service with the requested access rights.
fn open_service(access: ServiceAccess) -> Result<Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("failed to open the Service Control Manager")?;
    manager.open_service(SERVICE_NAME, access).with_context(|| {
        format!("service \"{SERVICE_NAME}\" is not installed — run `printdog service install`")
    })
}

/// Stop any prior installation and delete it, then wait until the SCM has
/// fully removed it so a follow-up `create_service` won't hit
/// ERROR_SERVICE_MARKED_FOR_DELETE.
fn remove_existing_service(manager: &ServiceManager) -> Result<()> {
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
    let service = match manager.open_service(SERVICE_NAME, access) {
        Ok(service) => service,
        Err(_) => return Ok(()), // not installed — nothing to remove
    };
    stop_if_running(&service);
    service
        .delete()
        .context("failed to delete the existing PrintDog service")?;
    drop(service);

    for _ in 0..50 {
        if manager
            .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
            .is_err()
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

fn stop_if_running(service: &Service) {
    if let Ok(status) = service.query_status()
        && status.current_state != ServiceState::Stopped
    {
        let _ = service.stop();
        wait_for_state(
            service,
            ServiceState::Stopped,
            STOP_WAIT + Duration::from_secs(10),
        );
    }
}

fn wait_for_state(service: &Service, target: ServiceState, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(status) = service.query_status()
            && status.current_state == target
        {
            return;
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn report_state(service: &Service) -> Result<()> {
    let status = service
        .query_status()
        .context("failed to query the service status")?;
    println!(
        "Service \"{SERVICE_NAME}\": {}",
        describe_state(status.current_state)
    );
    Ok(())
}

fn describe_state(state: ServiceState) -> &'static str {
    match state {
        ServiceState::Stopped => "Stopped",
        ServiceState::StartPending => "StartPending",
        ServiceState::StopPending => "StopPending",
        ServiceState::Running => "Running",
        ServiceState::ContinuePending => "ContinuePending",
        ServiceState::PausePending => "PausePending",
        ServiceState::Paused => "Paused",
    }
}

/// Resolve the config path to an absolute path. The SCM launches the service
/// with CWD = system32, so the binPath must carry an absolute `--config`.
fn resolve_config_path(config_path: Option<&Path>, exe: &Path) -> PathBuf {
    let raw = match config_path {
        Some(path) => path.to_path_buf(),
        None => exe
            .parent()
            .map(|dir| dir.join("printdog.toml"))
            .unwrap_or_else(|| PathBuf::from("printdog.toml")),
    };
    if raw.is_absolute() {
        raw
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&raw))
            .unwrap_or(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_log_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "printdog-service-log-{label}-{}",
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn bounded_writer_truncates_large_event() {
        let dir = temp_log_dir("truncate");
        let sink = Arc::new(RollingLogSink::new(dir.clone(), "service.log", 1024, 3));
        {
            let mut writer = BoundedLogWriter::new(sink, 64);
            writer.write_all(&vec![b'x'; 1024]).unwrap();
        }

        let bytes = fs::read(dir.join("service.log")).unwrap();
        assert!(bytes.len() <= 64);
        assert!(String::from_utf8_lossy(&bytes).contains("<truncated>"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rolling_sink_keeps_fixed_file_count_and_size() {
        let dir = temp_log_dir("rotate");
        let sink = RollingLogSink::new(dir.clone(), "service.log", 40, 3);

        for index in 0..10 {
            sink.write_line(format!("line-{index}-0123456789\n").as_bytes())
                .unwrap();
        }

        let current = dir.join("service.log");
        let first_archive = dir.join("service.log.1");
        let second_archive = dir.join("service.log.2");
        let third_archive = dir.join("service.log.3");

        assert!(current.exists());
        assert!(first_archive.exists());
        assert!(second_archive.exists());
        assert!(!third_archive.exists());
        for path in [&current, &first_archive, &second_archive] {
            assert!(fs::metadata(path).unwrap().len() <= 40);
        }
        let _ = fs::remove_dir_all(dir);
    }
}
