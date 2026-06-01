mod admin;
mod api;
mod cli;
mod config;
mod db;
mod db_log;
mod maintenance;
mod models;
mod perf;
mod print;
mod runtime;
#[cfg(windows)]
mod service;
mod services;
mod sources;
mod storage;
mod webhook;
mod worker;

use anyhow::{Context, Result, anyhow};
use api::AppState;
use clap::Parser;
use cli::{Cli, Commands};
use config::Config;
use db::Db;
use futures_util::FutureExt;
use services::JobService;
use std::future::{Future, IntoFuture};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

fn main() -> Result<()> {
    let cli = Cli::parse();

    // The Windows service control dispatcher must take over the process
    // before any tokio runtime exists, so `service run` is intercepted here.
    #[cfg(windows)]
    if matches!(
        cli.command,
        Some(Commands::Service(ref args)) if matches!(args.command, cli::ServiceCommand::Run)
    ) {
        return service::run_dispatcher();
    }

    init_logging();
    run(cli)
}

fn run(cli: Cli) -> Result<()> {
    let config_path = cli.config.clone();
    let resolved_config_path = Config::resolve_path(config_path.as_deref())?;
    let mut config = Config::load(Some(&resolved_config_path))?;
    if let Some(api_url) = cli.api_url {
        config.client.api_url = api_url;
    }
    if let Some(api_token) = cli.api_token {
        config.client.api_token = Some(api_token);
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        match cli.command.unwrap_or(Commands::Serve) {
            Commands::Serve => serve(config, resolved_config_path, shutdown_signal(), || {}).await,
            command => cli::run_client(&config, config_path.as_deref(), command).await,
        }
    })
}

/// Run the print server until `shutdown` resolves. `on_ready` fires once the
/// listener is bound — the Windows service path uses it to report `Running`
/// to the SCM.
pub(crate) async fn serve<S>(
    config: Config,
    config_path: PathBuf,
    shutdown: S,
    on_ready: impl FnOnce(),
) -> Result<()>
where
    S: Future<Output = ()> + Send + 'static,
{
    validate_config(&config)?;
    storage::ensure_layout(&config.storage_path()).await?;

    let db = Db::open(&config.database_path())?;
    db_log::install(db.clone());
    db.seed_printers(&config.printers)?;
    let recovery = db.recover_stale_jobs(config.worker.processing_timeout_secs)?;

    let config = Arc::new(config);
    if recovery.recovered > 0 {
        tracing::info!(
            recovered = recovery.recovered,
            needs_attention = recovery.needs_attention.len(),
            "recovered stale jobs"
        );
        for job in recovery.needs_attention {
            if let Err(err) =
                webhook::enqueue_needs_attention_delivery(db.clone(), config.clone(), job.clone())
                    .await
            {
                tracing::warn!(
                    job_id = %job.id,
                    error = %err,
                    "failed to enqueue needs_attention webhook"
                );
            }
        }
    }
    let queue_signal = worker::QueueSignal::new();
    let limits = runtime::LimitGuards::from_config(&config.limits);
    let jobs = JobService::new(db.clone(), config.clone(), limits.clone());
    tracing::info!(
        max_inflight_uploads = config.limits.max_inflight_uploads,
        max_concurrent_pipe_accepts = config.limits.max_concurrent_pipe_accepts,
        max_concurrent_jobs = config.limits.max_concurrent_jobs,
        "limits configured"
    );
    let state = AppState {
        db: db.clone(),
        config: config.clone(),
        config_path: Arc::new(config_path),
        jobs,
        queue_signal: queue_signal.clone(),
    };

    let _worker = if config.worker.enabled {
        Some(worker::spawn(
            db.clone(),
            config.clone(),
            limits.clone(),
            queue_signal.clone(),
        ))
    } else {
        tracing::warn!("worker disabled by config");
        None
    };
    let _webhook_worker = webhook::spawn_outbox_worker(db.clone(), config.clone());
    let _maintenance_worker = if config.maintenance.enabled {
        Some(maintenance::spawn(db.clone(), config.clone()))
    } else {
        tracing::warn!("maintenance cleanup disabled by config");
        None
    };
    // Requeue jobs orphaned by a panicked worker task. Runs on its own short
    // cadence (tied to processing_timeout_secs), independent of the infrequent
    // cleanup loop above. Gated by the same flag for parity with the prior
    // behaviour where recovery lived inside the cleanup tick.
    let _stale_recovery_worker = if config.maintenance.enabled {
        Some(maintenance::spawn_stale_recovery(
            db.clone(),
            config.clone(),
        ))
    } else {
        None
    };
    let _pipe_acceptor = sources::pipe::spawn(
        config.clone(),
        state.jobs.clone(),
        limits.clone(),
        queue_signal.clone(),
    );

    let addr = config.addr()?;
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(%addr, "printdog listening");

    on_ready();

    // `shared()` lets the same shutdown signal both drive axum's graceful
    // drain and arm an independent hard deadline, so a stuck connection can't
    // hang the Windows service stop indefinitely.
    let shutdown = shutdown.shared();
    let drain_deadline = {
        let shutdown = shutdown.clone();
        async move {
            shutdown.await;
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
    };
    let server = axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown.clone())
        .into_future();

    tokio::select! {
        result = server => result?,
        _ = drain_deadline => {
            tracing::warn!("graceful shutdown exceeded 20s deadline; forcing exit");
        }
    }

    Ok(())
}

pub(crate) fn validate_config(config: &Config) -> Result<()> {
    if config.database.driver != "redb" {
        return Err(anyhow!("PrintDog supports only database.driver = \"redb\""));
    }
    if config.queue.driver != "redb" {
        return Err(anyhow!("PrintDog supports only queue.driver = \"redb\""));
    }
    if config.storage.driver != "local" {
        return Err(anyhow!("V1 supports only storage.driver = \"local\""));
    }
    if config.security.require_auth
        && config
            .security
            .api_token
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
    {
        return Err(anyhow!(
            "security.require_auth=true requires security.api_token or PRINTDOG_API_TOKEN"
        ));
    }
    if !config.security.require_auth && !is_loopback_bind_host(&config.server.host) {
        return Err(anyhow!(
            "server.host={} is not loopback; set security.require_auth=true with security.api_token before binding outside localhost",
            config.server.host
        ));
    }
    if config.worker.max_attempts < 1 {
        return Err(anyhow!("worker.max_attempts must be at least 1"));
    }
    if config.worker.processing_timeout_secs < 1 {
        return Err(anyhow!("worker.processing_timeout_secs must be at least 1"));
    }
    if config.print.timeout_secs < 1 {
        return Err(anyhow!("print.timeout_secs must be at least 1"));
    }
    if config.webhook.max_attempts < 1 {
        return Err(anyhow!("webhook.max_attempts must be at least 1"));
    }
    if config.webhook.timeout_secs < 1 {
        return Err(anyhow!("webhook.timeout_secs must be at least 1"));
    }
    if config.maintenance.retention_days < 1 {
        return Err(anyhow!("maintenance.retention_days must be at least 1"));
    }
    if config.maintenance.needs_attention_retention_days < 1 {
        return Err(anyhow!(
            "maintenance.needs_attention_retention_days must be at least 1"
        ));
    }
    if config.print.mode == "command" {
        let command = config
            .print
            .command
            .as_ref()
            .ok_or_else(|| anyhow!("print.mode=command requires [print.command]"))?;
        if command.program.trim().is_empty() {
            return Err(anyhow!("print.command.program is required"));
        }
    }
    if let Some(url) = config.webhook.url.as_deref() {
        webhook::validate_configured_webhook_url(url)
            .with_context(|| "invalid webhook.url in configuration")?;
    }
    Ok(())
}

fn is_loopback_bind_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|addr| addr.is_loopback())
        .unwrap_or(false)
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("printdog=info,tower_http=info"));
    let fmt_layer = tracing_subscriber::fmt::layer().with_target(false);
    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(db_log::layer())
        .with(filter)
        .init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install terminate signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_config_rejects_non_loopback_without_auth() {
        let mut config = Config::default();
        config.server.host = "0.0.0.0".to_string();
        config.security.require_auth = false;

        let err = validate_config(&config).unwrap_err();

        assert!(err.to_string().contains("not loopback"));
    }

    #[test]
    fn validate_config_allows_non_loopback_with_auth_token() {
        let mut config = Config::default();
        config.server.host = "0.0.0.0".to_string();
        config.security.require_auth = true;
        config.security.api_token = Some("secret".to_string());

        validate_config(&config).unwrap();
    }
}
