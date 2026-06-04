use crate::config::Config;
use crate::db::Db;
use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_FILE_LINES: usize = 2_000;
const MAX_FILES: usize = 16;
const MAX_TAIL_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct LogQueryResult {
    pub source: String,
    pub directory: String,
    pub files: Vec<String>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
    pub lines: Vec<LogLine>,
}

#[derive(Debug, Serialize)]
pub struct LogLine {
    pub file: String,
    pub text: String,
}

pub async fn query_redb_path_logs(
    path: &Path,
    display_name: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
) -> Result<LogQueryResult> {
    let path = path.to_path_buf();
    let display_name = display_name.to_string();
    let query_owned = query.map(ToOwned::to_owned);
    let rows = tokio::task::spawn_blocking(move || {
        let db = Db::open(&path)?;
        db.list_logs_page("all", offset, limit, query_owned.as_deref())
    })
    .await
    .context("redb log query task failed")??;

    Ok(LogQueryResult {
        source: "redb-file".to_string(),
        directory: display_name,
        files: vec!["redb:logs".to_string()],
        total: rows.total,
        offset: rows.offset,
        limit: rows.limit,
        has_more: rows.has_more,
        lines: rows
            .logs
            .into_iter()
            .map(|row| LogLine {
                file: row.source,
                text: row.text,
            })
            .collect(),
    })
}

pub async fn query_logs(
    db: Db,
    config_path: &Path,
    config: &Config,
    source: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
) -> Result<LogQueryResult> {
    let source = LogSource::resolve(config_path, config, source)?;
    if source.kind == LogSourceKind::Database {
        let source_name = source.name.clone();
        let query_owned = query.map(ToOwned::to_owned);
        let db_path = config.database_path();
        let page = db
            .blocking(move |db| {
                db.list_logs_page(&source_name, offset, limit, query_owned.as_deref())
            })
            .await?;
        return Ok(LogQueryResult {
            source: source.name,
            directory: db_path.display().to_string(),
            files: vec!["redb:logs".to_string()],
            total: page.total,
            offset: page.offset,
            limit: page.limit,
            has_more: page.has_more,
            lines: page
                .logs
                .into_iter()
                .map(|row| LogLine {
                    file: row.source,
                    text: row.text,
                })
                .collect(),
        });
    }
    let limit = limit.clamp(1, MAX_FILE_LINES);
    let needle = query
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.to_ascii_lowercase());

    tokio::task::spawn_blocking(move || {
        let files = discover_files(&source)?;
        let mut selected = Vec::<LogLine>::new();
        let mut used_files = Vec::<String>::new();

        for path in files.iter().take(MAX_FILES) {
            used_files.push(path.display().to_string());
            let file_name = path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_string();
            let tail = tail_lines(path, limit)?;
            for line in tail.into_iter().rev() {
                if let Some(needle) = &needle
                    && !line.to_ascii_lowercase().contains(needle)
                {
                    continue;
                }
                selected.push(LogLine {
                    file: file_name.clone(),
                    text: line,
                });
                if selected.len() >= limit {
                    break;
                }
            }
            if selected.len() >= limit {
                break;
            }
        }

        selected.reverse();
        Ok(LogQueryResult {
            source: source.name,
            directory: source.dir.display().to_string(),
            files: used_files,
            total: selected.len(),
            offset: 0,
            limit,
            has_more: false,
            lines: selected,
        })
    })
    .await
    .context("log query task failed")?
}

struct LogSource {
    name: String,
    dir: PathBuf,
    prefix: Option<&'static str>,
    recursive: bool,
    kind: LogSourceKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogSourceKind {
    Database,
    Files,
}

impl LogSource {
    fn resolve(config_path: &Path, config: &Config, source: &str) -> Result<Self> {
        let install_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        match source {
            "daemon" => Ok(Self {
                name: "daemon".to_string(),
                dir: install_dir.join("logs"),
                prefix: Some("printdog.log"),
                recursive: false,
                kind: LogSourceKind::Database,
            }),
            "all" | "redb" => Ok(Self {
                name: "all".to_string(),
                dir: install_dir.join("logs"),
                prefix: None,
                recursive: false,
                kind: LogSourceKind::Database,
            }),
            "filter" => Ok(Self {
                name: "filter".to_string(),
                dir: filter_log_dir(config),
                prefix: Some("filter-"),
                recursive: false,
                kind: LogSourceKind::Database,
            }),
            "diagnostics" => Ok(Self {
                name: "diagnostics".to_string(),
                dir: filter_log_dir(config),
                prefix: None,
                recursive: true,
                kind: LogSourceKind::Files,
            }),
            other => Err(anyhow!(
                "unknown log source '{other}', expected daemon, filter, or diagnostics"
            )),
        }
    }
}

fn filter_log_dir(config: &Config) -> PathBuf {
    if let Some(dir) = config.capture.log_dir.as_deref().map(str::trim)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("PrintDog")
        .join("filter")
}

fn discover_files(source: &LogSource) -> Result<Vec<PathBuf>> {
    if !source.dir.exists() {
        return Ok(Vec::new());
    }

    let mut files = Vec::new();
    collect_files(&source.dir, source.prefix, source.recursive, &mut files)?;
    files.sort_by(|left, right| {
        modified(right)
            .cmp(&modified(left))
            .then_with(|| right.cmp(left))
    });
    Ok(files)
}

fn collect_files(
    dir: &Path,
    prefix: Option<&str>,
    recursive: bool,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let metadata = entry.metadata()?;
        if metadata.is_dir() && recursive {
            collect_files(&path, prefix, recursive, files)?;
            continue;
        }
        if !metadata.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if let Some(prefix) = prefix
            && !name.starts_with(prefix)
        {
            continue;
        }
        if recursive && !name.ends_with(".log") {
            continue;
        }
        files.push(path);
    }
    Ok(())
}

fn modified(path: &Path) -> SystemTime {
    path.metadata()
        .and_then(|metadata| metadata.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn tail_lines(path: &Path, limit: usize) -> Result<Vec<String>> {
    let mut file =
        File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let len = file.metadata()?.len();
    let tail_len = len.min(MAX_TAIL_BYTES);
    let start = len.saturating_sub(tail_len);
    let drop_partial_first_line = if start > 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        let mut previous = [0_u8; 1];
        file.read_exact(&mut previous)?;
        previous[0] != b'\n'
    } else {
        false
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(tail_len as usize);
    file.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text
        .lines()
        .map(|line| line.trim_end_matches('\r').to_string())
        .collect();
    if drop_partial_first_line && !lines.is_empty() {
        lines.remove(0);
    }
    if lines.len() > limit {
        Ok(lines.split_off(lines.len() - limit))
    } else {
        Ok(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CreateLogRecord;
    use std::fs;
    use uuid::Uuid;

    #[tokio::test]
    async fn query_daemon_logs_returns_tail_and_filter() {
        let root = std::env::temp_dir().join(format!("printdog-logs-{}", Uuid::new_v4()));
        let config_path = root.join("printdog.toml");
        let mut config = Config::default();
        config.database.path = root.join("printdog.redb").display().to_string();
        let db = Db::open(&config.database_path()).unwrap();
        db.insert_log(CreateLogRecord {
            source: "daemon".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: "one".to_string(),
            fields_json: None,
            text: "one".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        })
        .unwrap();
        db.insert_log(CreateLogRecord {
            source: "daemon".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: "needle two".to_string(),
            fields_json: None,
            text: "needle two".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        })
        .unwrap();
        db.insert_log(CreateLogRecord {
            source: "daemon".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: "needle four".to_string(),
            fields_json: None,
            text: "needle four".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        })
        .unwrap();

        let result = query_logs(db, &config_path, &config, "daemon", 0, 10, Some("needle"))
            .await
            .unwrap();

        assert_eq!(result.lines.len(), 2);
        assert!(result.lines[0].text.contains("needle two"));
        assert!(result.lines[1].text.contains("needle four"));
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn query_all_database_logs_returns_every_redb_source() {
        let root = std::env::temp_dir().join(format!("printdog-logs-{}", Uuid::new_v4()));
        let config_path = root.join("printdog.toml");
        let mut config = Config::default();
        config.database.path = root.join("printdog.redb").display().to_string();
        let db = Db::open(&config.database_path()).unwrap();
        db.insert_log(CreateLogRecord {
            source: "daemon".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: "daemon one".to_string(),
            fields_json: None,
            text: "daemon one".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        })
        .unwrap();
        db.insert_log(CreateLogRecord {
            source: "filter".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: "filter two".to_string(),
            fields_json: None,
            text: "filter two".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        })
        .unwrap();

        let result = query_logs(db, &config_path, &config, "all", 0, 200, None)
            .await
            .unwrap();

        assert_eq!(result.source, "all");
        assert_eq!(result.files, vec!["redb:logs"]);
        assert_eq!(result.lines.len(), 2);
        assert_eq!(result.lines[0].text, "daemon one");
        assert_eq!(result.lines[1].text, "filter two");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn tail_lines_keeps_boundary_aligned_first_line() {
        let root = std::env::temp_dir().join(format!("printdog-logs-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("large.log");
        let first_tail_line = "first complete tail line\n";
        let mut tail = first_tail_line.as_bytes().to_vec();
        tail.resize(MAX_TAIL_BYTES as usize, b'x');
        fs::write(&path, [b"prefix\n".as_slice(), tail.as_slice()].concat()).unwrap();

        let lines = tail_lines(&path, 10).unwrap();

        assert_eq!(lines.first().unwrap(), "first complete tail line");
        let _ = fs::remove_dir_all(root);
    }
}
