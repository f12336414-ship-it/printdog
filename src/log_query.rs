use crate::db::{Db, LogPage};
use anyhow::{Context, Result, anyhow, bail};
use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_LOG_QUERY_LIMIT: usize = 5_000;

pub fn query_database_logs(
    path: &Path,
    source: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
) -> Result<LogPage> {
    if !path.is_file() {
        bail!("log database does not exist: {}", path.display());
    }

    let mut last_error = None;
    for _ in 0..3 {
        let snapshot = match DatabaseSnapshot::copy_from(path) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                last_error = Some(err);
                continue;
            }
        };
        match query_snapshot_logs(&snapshot.path, source, offset, limit, query) {
            Ok(page) => return Ok(page),
            Err(err) => last_error = Some(err),
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow!("failed to query log database snapshot")))
        .with_context(|| format!("failed to query log database {}", path.display()))
}

fn query_snapshot_logs(
    path: &Path,
    source: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
) -> Result<LogPage> {
    let db = Db::open(path)?;
    db.list_logs_page(source, offset, limit.clamp(1, MAX_LOG_QUERY_LIMIT), query)
}

struct DatabaseSnapshot {
    path: PathBuf,
}

impl DatabaseSnapshot {
    fn copy_from(source: &Path) -> Result<Self> {
        let file_name = source
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("printdog.redb");
        let path = std::env::temp_dir().join(format!(
            "printdog-log-query-{}-{file_name}",
            uuid::Uuid::new_v4()
        ));
        fs::copy(source, &path).with_context(|| {
            format!(
                "failed to snapshot log database {}; if PrintDog is running, stop the service first or pass --database pointing to a copied database",
                source.display()
            )
        })?;
        Ok(Self { path })
    }
}

impl Drop for DatabaseSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::CreateLogRecord;
    use chrono::Utc;

    fn temp_db_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "printdog-log-query-{label}-{}.redb",
            uuid::Uuid::new_v4()
        ))
    }

    fn log_record(text: &str) -> CreateLogRecord {
        CreateLogRecord {
            source: "daemon".to_string(),
            level: "INFO".to_string(),
            target: None,
            message: text.to_string(),
            fields_json: None,
            text: text.to_string(),
            job_id: None,
            connection_id: None,
            created_at: Some(Utc::now()),
        }
    }

    #[test]
    fn query_uses_snapshot_without_touching_source_database() {
        let path = temp_db_path("snapshot");
        let db = Db::open(&path).unwrap();
        db.insert_log(log_record("snapshot query works")).unwrap();
        drop(db);
        let before = fs::read(&path).unwrap();

        let page = query_database_logs(&path, "all", 0, 10, Some("snapshot")).unwrap();
        let after = fs::read(&path).unwrap();

        assert_eq!(page.logs.len(), 1);
        assert_eq!(page.logs[0].text, "snapshot query works");
        assert_eq!(before, after);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_database_is_not_created_by_query() {
        let path = temp_db_path("missing");

        let err = query_database_logs(&path, "all", 0, 10, None).unwrap_err();

        assert!(err.to_string().contains("log database does not exist"));
        assert!(!path.exists());
    }
}
