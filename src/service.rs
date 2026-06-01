//! Windows service integration for printdog.
//!
//! `service run` is the SCM entry point: it hands the process to the Windows
//! Service Control Manager dispatcher, reports lifecycle state, and runs the
//! print server under a manually-built tokio runtime. The install / uninstall
//! / start / stop / restart / status helpers wrap the SCM so the daemon runs
//! as a real Windows service (autostart, crash-restart, no Spooler SCM dependency)
//! instead of a Scheduled Task.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;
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

/// The service has no console. Normal logs are captured by the DB layer after
/// the database opens; startup failures are written by `write_service_exception_log`.
fn init_service_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("printdog=info,tower_http=info"));
    let _ = tracing_subscriber::registry()
        .with(crate::db_log::layer())
        .with(filter)
        .try_init();
}

fn write_service_exception_log(err: &anyhow::Error) {
    let log_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("logs")))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let _ = std::fs::create_dir_all(&log_dir);
    let path = log_dir.join("printdog-service-exception.log");
    let line = format!(
        "{} printdog service exited with error: {err:#}\n",
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, line.as_bytes()));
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
