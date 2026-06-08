use anyhow::Result;
use clap::Parser;
use printdog::config::Config;
use printdog::log_tool::{self, LogArgs};
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(name = "printdog-logs")]
#[command(about = "Standalone PrintDog database log query tool")]
struct Cli {
    /// Config file path. Defaults to printdog.toml next to this executable.
    #[arg(long, env = "PRINTDOG_CONFIG")]
    config: Option<PathBuf>,

    #[command(flatten)]
    logs: LogArgs,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = resolve_config_path(cli.config.as_deref())?;
    let config = Config::load(Some(&config_path))?;
    log_tool::run(&config, cli.logs).await
}

fn resolve_config_path(requested: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = requested {
        return Config::resolve_path(Some(path));
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("printdog.toml");
        if sibling.exists() {
            return Ok(sibling);
        }
    }

    Config::resolve_path(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_query_options() {
        let cli = Cli::try_parse_from([
            "printdog-logs",
            "--source",
            "filter",
            "--limit",
            "25",
            "--q",
            "failed",
            "--json",
        ])
        .unwrap();

        assert_eq!(cli.logs.source, "filter");
        assert_eq!(cli.logs.limit, 25);
        assert_eq!(cli.logs.query.as_deref(), Some("failed"));
        assert!(cli.logs.json);
    }
}
