use anyhow::{Context, Result};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::fs;
use uuid::Uuid;

pub fn new_job_id() -> String {
    format!("job_{}", Uuid::new_v4().simple())
}

pub async fn ensure_layout(storage_root: &Path) -> Result<()> {
    fs::create_dir_all(jobs_dir(storage_root))
        .await
        .with_context(|| format!("failed to create {}", jobs_dir(storage_root).display()))?;
    fs::create_dir_all(tmp_dir(storage_root))
        .await
        .with_context(|| format!("failed to create {}", tmp_dir(storage_root).display()))?;
    Ok(())
}

pub fn tmp_upload_path(storage_root: &Path, job_id: &str) -> PathBuf {
    tmp_dir(storage_root).join(format!("{job_id}.upload"))
}

pub fn job_dir(storage_root: &Path, job_id: &str) -> PathBuf {
    jobs_dir(storage_root).join(job_id)
}

pub async fn persist_upload<T: Serialize>(
    storage_root: &Path,
    job_id: &str,
    tmp_path: &Path,
    input_filename: &str,
    metadata: &T,
) -> Result<(PathBuf, PathBuf)> {
    let job_dir = job_dir(storage_root, job_id);
    fs::create_dir_all(&job_dir)
        .await
        .with_context(|| format!("failed to create {}", job_dir.display()))?;

    let input_path = job_dir.join(safe_input_filename(input_filename));
    match fs::rename(tmp_path, &input_path).await {
        Ok(()) => {}
        Err(_) => {
            fs::copy(tmp_path, &input_path).await.with_context(|| {
                format!(
                    "failed to copy upload {} to {}",
                    tmp_path.display(),
                    input_path.display()
                )
            })?;
            let _ = fs::remove_file(tmp_path).await;
        }
    }

    let metadata_path = job_dir.join("metadata.json");
    let metadata_json = serde_json::to_vec_pretty(metadata)?;
    fs::write(&metadata_path, metadata_json)
        .await
        .with_context(|| format!("failed to write {}", metadata_path.display()))?;

    Ok((input_path, metadata_path))
}

fn safe_input_filename(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "input.bin".to_string();
    }

    let filename = Path::new(trimmed)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("input.bin");
    let sanitized: String = filename
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();

    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "input.bin".to_string()
    } else {
        sanitized
    }
}

pub async fn remove_file_if_exists(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path).await;
    }
}

pub async fn remove_job_dir_if_exists(storage_root: &Path, job_id: &str) {
    let path = job_dir(storage_root, job_id);
    if path.exists() {
        let _ = fs::remove_dir_all(path).await;
    }
}

pub async fn remove_stale_tmp_uploads(storage_root: &Path, max_age: Duration) -> Result<usize> {
    let dir = tmp_dir(storage_root);
    if !dir.exists() {
        return Ok(0);
    }

    let mut removed = 0;
    let mut entries = fs::read_dir(&dir)
        .await
        .with_context(|| format!("failed to read {}", dir.display()))?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified.elapsed().unwrap_or_default() >= max_age {
            let _ = fs::remove_file(path).await;
            removed += 1;
        }
    }

    Ok(removed)
}

fn jobs_dir(storage_root: &Path) -> PathBuf {
    storage_root.join("jobs")
}

fn tmp_dir(storage_root: &Path) -> PathBuf {
    storage_root.join("tmp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    #[derive(Serialize)]
    struct Metadata {
        id: String,
        printer: String,
    }

    #[tokio::test]
    async fn persists_upload_with_metadata() {
        let root = std::env::temp_dir().join(format!("printdog-storage-{}", Uuid::new_v4()));
        ensure_layout(&root).await.unwrap();

        let job_id = "job_test";
        let tmp_path = tmp_upload_path(&root, job_id);
        fs::write(&tmp_path, b"%PDF-1.7\n").await.unwrap();

        let metadata = Metadata {
            id: job_id.to_string(),
            printer: "default".to_string(),
        };
        let (input_path, metadata_path) =
            persist_upload(&root, job_id, &tmp_path, "input.pdf", &metadata)
                .await
                .unwrap();

        assert_eq!(fs::read(&input_path).await.unwrap(), b"%PDF-1.7\n");
        let metadata_json = fs::read_to_string(&metadata_path).await.unwrap();
        assert!(metadata_json.contains("\"id\": \"job_test\""));
        assert!(!tmp_path.exists());

        let _ = fs::remove_dir_all(root).await;
    }
}
