mod api;
mod cli;
mod config;
mod db;
mod ipp;
mod maintenance;
mod models;
mod perf;
mod print;
mod runtime;
mod services;
mod sources;
mod storage;
mod webhook;
mod worker;

use anyhow::{Result, anyhow};
use api::AppState;
use clap::Parser;
use cli::{Cli, Commands};
use config::Config;
use db::Db;
use services::JobService;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();

    let cli = Cli::parse();
    let config_path = cli.config.clone();
    let mut config = Config::load(config_path.as_deref())?;
    if let Some(api_url) = cli.api_url {
        config.client.api_url = api_url;
    }
    if let Some(api_token) = cli.api_token {
        config.client.api_token = Some(api_token);
    }

    match cli.command.unwrap_or(Commands::Serve) {
        Commands::Serve => serve(config).await,
        command => cli::run_client(&config, config_path.as_deref(), command).await,
    }
}

async fn serve(config: Config) -> Result<()> {
    validate_config(&config)?;
    storage::ensure_layout(&config.storage_path()).await?;

    let db = Db::open(&config.database_path())?;
    db.seed_printers(&config.printers)?;
    let recovered = db.recover_stale_jobs(config.worker.processing_timeout_secs)?;
    if recovered > 0 {
        tracing::info!(recovered, "recovered stale jobs");
    }

    let config = Arc::new(config);
    let queue_signal = worker::QueueSignal::new();
    let jobs = JobService::new(db.clone(), config.clone());
    let limits = runtime::LimitGuards::from_config(&config.limits);
    tracing::info!(
        max_inflight_uploads = config.limits.max_inflight_uploads,
        max_concurrent_pipe_accepts = config.limits.max_concurrent_pipe_accepts,
        max_concurrent_jobs = config.limits.max_concurrent_jobs,
        "limits configured"
    );
    let state = AppState {
        db: db.clone(),
        config: config.clone(),
        jobs,
        ipp: ipp::IppRuntime::new(),
        queue_signal: queue_signal.clone(),
        limits: limits.clone(),
    };

    let _worker = if config.worker.enabled {
        Some(worker::spawn(
            db.clone(),
            config.clone(),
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
    let _pipe_acceptor = sources::pipe::spawn(
        config.clone(),
        state.jobs.clone(),
        limits.clone(),
        queue_signal.clone(),
    );

    let addr = config.addr()?;
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(%addr, "printdog listening");

    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

fn validate_config(config: &Config) -> Result<()> {
    if config.database.driver != "sqlite" {
        return Err(anyhow!("V1 supports only database.driver = \"sqlite\""));
    }
    if config.queue.driver != "sqlite" {
        return Err(anyhow!("V1 supports only queue.driver = \"sqlite\""));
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
    Ok(())
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("printdog=info,tower_http=info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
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
