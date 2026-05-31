use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
    tmp_dir(storage_root).join(format!("{}.upload", safe_job_id_component(job_id)))
}

pub fn job_dir(storage_root: &Path, job_id: &str) -> PathBuf {
    jobs_dir(storage_root).join(safe_job_id_component(job_id))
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
    sync_dir_best_effort(&jobs_dir(storage_root)).await;

    let input_path = job_dir.join(safe_input_filename(input_filename));
    sync_file(tmp_path).await?;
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
            sync_file(&input_path).await?;
            let _ = fs::remove_file(tmp_path).await;
        }
    }

    let metadata_path = job_dir.join("metadata.json");
    let metadata_json = serde_json::to_vec_pretty(metadata)?;
    let mut metadata_file = File::create(&metadata_path)
        .await
        .with_context(|| format!("failed to create {}", metadata_path.display()))?;
    metadata_file
        .write_all(&metadata_json)
        .await
        .with_context(|| format!("failed to write {}", metadata_path.display()))?;
    metadata_file
        .sync_all()
        .await
        .with_context(|| format!("failed to sync {}", metadata_path.display()))?;
    sync_dir_best_effort(&job_dir).await;

    Ok((input_path, metadata_path))
}

async fn sync_file(path: &Path) -> Result<()> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .await
        .with_context(|| format!("failed to open {} for sync", path.display()))?
        .sync_all()
        .await
        .with_context(|| format!("failed to sync {}", path.display()))
}

async fn sync_dir_best_effort(path: &Path) {
    match File::open(path).await {
        Ok(file) => {
            if let Err(err) = file.sync_all().await {
                tracing::debug!(path = %path.display(), error = %err, "directory fsync not available");
            }
        }
        Err(err) => {
            tracing::debug!(path = %path.display(), error = %err, "directory open for fsync not available");
        }
    }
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

fn safe_job_id_component(job_id: &str) -> String {
    let sanitized: String = job_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        "job_invalid".to_string()
    } else {
        sanitized
    }
}

pub async fn remove_file_if_exists(path: &Path) {
    if path.exists() {
        let _ = fs::remove_file(path).await;
    }
}

/// Same-directory temp file for an atomic capture write:
/// `<dir>/.printdog-<job_id>-<stem>.pdf.tmp`. Living in the destination
/// directory lets the final `rename` be an atomic same-volume replace.
pub fn capture_tmp_path(dir: &Path, job_id: &str, stem: &str) -> PathBuf {
    dir.join(format!(".printdog-{job_id}-{stem}.pdf.tmp"))
}

/// Stream a file through SHA-256 and return the lowercase hex digest, without
/// loading the whole file into memory.
pub async fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)
        .await
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .await
            .with_context(|| format!("failed to read {} for hashing", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Remove orphaned capture temp files (`.printdog-*.tmp`) older than `max_age`
/// from a business `pdf_dir`. These are half-written files left by a crash
/// mid-capture. The finished `*.pdf` outputs are never touched.
pub async fn remove_stale_capture_tmp(dir: &Path, max_age: Duration) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }

    let mut removed = 0;
    let mut entries = fs::read_dir(dir)
        .await
        .with_context(|| format!("failed to read {}", dir.display()))?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with(".printdog-") && name.ends_with(".tmp")) {
            continue;
        }
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified.elapsed().unwrap_or_default() >= max_age {
            let _ = fs::remove_file(entry.path()).await;
            removed += 1;
        }
    }

    Ok(removed)
}

pub async fn remove_job_dir_if_exists(storage_root: &Path, job_id: &str) -> Result<bool> {
    let path = job_dir(storage_root, job_id);
    match fs::metadata(&path).await {
        Ok(_) => {
            fs::remove_dir_all(&path)
                .await
                .with_context(|| format!("failed to remove {}", path.display()))?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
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

    #[test]
    fn job_paths_sanitize_job_id_component() {
        let root = PathBuf::from("data");

        assert_eq!(
            job_dir(&root, "../outside")
                .strip_prefix(root.join("jobs"))
                .unwrap(),
            Path::new("___outside")
        );
        assert_eq!(
            tmp_upload_path(&PathBuf::from("data"), "job/../../x")
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            "job_______x.upload"
        );
    }
}
