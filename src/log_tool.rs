use crate::config::Config;
use crate::log_query;
use anyhow::Result;
use clap::Args;
use serde_json::json;
use std::path::PathBuf;

#[derive(Debug, Args)]
pub struct LogArgs {
    /// redb database path. Defaults to database.path from printdog.toml.
    #[arg(long)]
    pub database: Option<PathBuf>,

    /// Log source: all, redb, daemon, filter, or diagnostics.
    #[arg(long, default_value = "all")]
    pub source: String,

    /// Number of matching records to skip.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,

    /// Maximum records to return. Capped at 5000.
    #[arg(long, default_value_t = 200)]
    pub limit: usize,

    /// Case-insensitive substring search.
    #[arg(long = "q", alias = "query")]
    pub query: Option<String>,

    /// Print structured JSON instead of plain lines.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(config: &Config, args: LogArgs) -> Result<()> {
    let database = args.database.unwrap_or_else(|| config.database_path());
    let page = log_query::query_database_logs(
        &database,
        &args.source,
        args.offset,
        args.limit,
        args.query.as_deref(),
    )?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "database": database,
                "source": args.source,
                "total": page.total,
                "offset": page.offset,
                "limit": page.limit,
                "has_more": page.has_more,
                "logs": page.logs,
            }))?
        );
        return Ok(());
    }

    for log in &page.logs {
        println!("[{}] {}", log.source, log.text);
    }
    if page.has_more {
        eprintln!(
            "more logs available; rerun with --offset {}",
            page.offset.saturating_add(page.limit)
        );
    }
    Ok(())
}
