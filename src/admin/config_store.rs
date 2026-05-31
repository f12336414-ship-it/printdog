use crate::config::Config;
use anyhow::{Context, Result, anyhow};
use chrono::Local;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::fs;

const MAX_CONFIG_BYTES: usize = 1024 * 1024;

#[derive(Debug, Serialize)]
pub struct ConfigDocument {
    pub path: String,
    pub exists: bool,
    pub bytes: usize,
    pub toml: String,
    pub parsed: ConfigSummary,
}

#[derive(Debug, Serialize)]
pub struct ConfigSummary {
    pub server: ServerSummary,
    pub capture: CaptureSummary,
    pub webhook: WebhookSummary,
    pub database_driver: String,
    pub queue_driver: String,
    pub pipe_enabled: bool,
    pub pipe_target_printer: String,
}

#[derive(Debug, Serialize)]
pub struct WebhookSummary {
    /// Global webhook callback URL (`[webhook] url`). `None` when unset.
    pub url: Option<String>,
    /// Whether a signing secret is configured. The secret value itself is
    /// never echoed back to the browser.
    pub has_signing_secret: bool,
    pub timeout_secs: u64,
    pub max_attempts: i64,
}

#[derive(Debug, Serialize)]
pub struct ServerSummary {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Serialize)]
pub struct CaptureSummary {
    pub pdf_dir: Option<String>,
    pub log_dir: Option<String>,
    pub retention_days: Option<u32>,
    pub log_level: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SaveResult {
    pub path: String,
    pub backup_path: Option<String>,
    pub bytes: usize,
    pub restart_required: bool,
    pub restart_message: String,
}

#[derive(Debug, Deserialize)]
pub struct CaptureConfigPatch {
    pub pdf_dir: Option<String>,
    pub log_dir: Option<String>,
    pub retention_days: Option<u32>,
    pub log_level: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WebhookConfigPatch {
    /// New global callback URL. Empty / whitespace clears it.
    #[serde(default)]
    pub url: Option<String>,
    /// New signing secret. Empty / absent leaves the existing secret
    /// unchanged so that submitting the form without retyping the secret is
    /// non-destructive; clearing a secret is done via the advanced TOML.
    #[serde(default)]
    pub signing_secret: Option<String>,
}

pub async fn read_document(path: &Path) -> Result<ConfigDocument> {
    let (exists, toml) = if path.exists() {
        let raw = fs::read_to_string(path)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?;
        (true, raw)
    } else {
        (false, toml::to_string_pretty(&Config::default())?)
    };
    let parsed = parse_and_validate(&toml)?;
    Ok(ConfigDocument {
        path: path.display().to_string(),
        exists,
        bytes: toml.len(),
        toml,
        parsed: summarize(&parsed),
    })
}

pub async fn save_raw(path: &Path, raw: &str) -> Result<SaveResult> {
    if raw.len() > MAX_CONFIG_BYTES {
        return Err(anyhow!(
            "config is too large; limit is {MAX_CONFIG_BYTES} bytes"
        ));
    }
    parse_and_validate(raw)?;
    write_with_backup(path, raw).await
}

pub async fn save_capture_patch(path: &Path, patch: CaptureConfigPatch) -> Result<SaveResult> {
    let base = if path.exists() {
        fs::read_to_string(path)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?
    } else {
        toml::to_string_pretty(&Config::default())?
    };
    let mut config = parse_and_validate(&base)?;
    config.capture.pdf_dir = clean_optional(patch.pdf_dir);
    config.capture.log_dir = clean_optional(patch.log_dir);
    config.capture.retention_days = patch.retention_days;
    config.capture.log_level = clean_optional(patch.log_level);
    crate::validate_config(&config)?;
    let raw = toml::to_string_pretty(&config)?;
    write_with_backup(path, &raw).await
}

pub async fn save_webhook_patch(path: &Path, patch: WebhookConfigPatch) -> Result<SaveResult> {
    let base = if path.exists() {
        fs::read_to_string(path)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?
    } else {
        toml::to_string_pretty(&Config::default())?
    };
    let mut config = parse_and_validate(&base)?;

    let url = clean_optional(patch.url);
    if let Some(url) = url.as_deref() {
        // The global callback URL is operator-owned and may target internal
        // hosts, so validate with the configured-host policy. Surfacing the
        // error here gives the admin immediate feedback instead of a silently
        // dead webhook.
        crate::webhook::validate_configured_webhook_url(url)
            .map_err(|err| anyhow!("主动调用地址无效：{err}"))?;
    }
    config.webhook.url = url;
    // Only overwrite the secret when a non-empty value is supplied; leaving the
    // field blank keeps the current secret (the UI never echoes it back).
    if let Some(secret) = clean_optional(patch.signing_secret) {
        config.webhook.signing_secret = Some(secret);
    }

    crate::validate_config(&config)?;
    let raw = toml::to_string_pretty(&config)?;
    write_with_backup(path, &raw).await
}

fn parse_and_validate(raw: &str) -> Result<Config> {
    let mut config: Config = toml::from_str(raw).context("failed to parse TOML")?;
    crate::validate_config(&config)?;
    config.normalize_runtime();
    config.normalize_for_admin();
    Ok(config)
}

fn summarize(config: &Config) -> ConfigSummary {
    ConfigSummary {
        server: ServerSummary {
            host: config.server.host.clone(),
            port: config.server.port,
        },
        capture: CaptureSummary {
            pdf_dir: config.capture.pdf_dir.clone(),
            log_dir: config.capture.log_dir.clone(),
            retention_days: config.capture.retention_days,
            log_level: config.capture.log_level.clone(),
        },
        webhook: WebhookSummary {
            url: config.webhook.url.clone(),
            has_signing_secret: config
                .webhook
                .signing_secret
                .as_deref()
                .map(str::trim)
                .is_some_and(|value| !value.is_empty()),
            timeout_secs: config.webhook.timeout_secs,
            max_attempts: config.webhook.max_attempts,
        },
        database_driver: config.database.driver.clone(),
        queue_driver: config.queue.driver.clone(),
        pipe_enabled: config.pipe.enabled,
        pipe_target_printer: config.pipe.target_printer.clone(),
    }
}

fn clean_optional(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

async fn write_with_backup(path: &Path, raw: &str) -> Result<SaveResult> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let backup_path = if path.exists() {
        let backup = backup_path(path);
        fs::copy(path, &backup).await.with_context(|| {
            format!(
                "failed to back up {} to {}",
                path.display(),
                backup.display()
            )
        })?;
        Some(backup)
    } else {
        None
    };

    let tmp = temp_path(path);
    fs::write(&tmp, raw)
        .await
        .with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .await
        .with_context(|| format!("failed to publish {}", path.display()))?;

    Ok(SaveResult {
        path: path.display().to_string(),
        backup_path: backup_path.map(|path| path.display().to_string()),
        bytes: raw.len(),
        restart_required: true,
        restart_message: "配置已保存。重启 PrintDog 服务后 daemon 配置生效；如果修改了 [capture]，建议同时重启 Print Spooler，让 printdog_filter.dll 重新加载配置。"
            .to_string(),
    })
}

fn backup_path(path: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("printdog.toml");
    path.with_file_name(format!("{file_name}.bak-{stamp}"))
}

fn temp_path(path: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S-%3f");
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("printdog.toml");
    path.with_file_name(format!(".{file_name}.{stamp}.tmp"))
}

trait AdminNormalize {
    fn normalize_for_admin(&mut self);
}

impl AdminNormalize for Config {
    fn normalize_for_admin(&mut self) {
        self.capture.pdf_dir = clean_optional(self.capture.pdf_dir.take());
        self.capture.log_dir = clean_optional(self.capture.log_dir.take());
        self.capture.log_level = clean_optional(self.capture.log_level.take());
        self.webhook.url = clean_optional(self.webhook.url.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn save_raw_rejects_invalid_toml_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("printdog-admin-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("printdog.toml");
        let original = toml::to_string_pretty(&Config::default()).unwrap();
        fs::write(&path, &original).await.unwrap();

        let result = save_raw(&path, "not = [valid").await;

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).await.unwrap(), original);
        let _ = fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn save_capture_patch_writes_backup_and_capture_values() {
        let dir = std::env::temp_dir().join(format!("printdog-admin-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("printdog.toml");
        fs::write(&path, toml::to_string_pretty(&Config::default()).unwrap())
            .await
            .unwrap();

        let result = save_capture_patch(
            &path,
            CaptureConfigPatch {
                pdf_dir: Some(" D:/PrintDogOut ".to_string()),
                log_dir: Some("D:/PrintDogLogs".to_string()),
                retention_days: Some(1),
                log_level: Some("info".to_string()),
            },
        )
        .await
        .unwrap();

        assert!(result.restart_required);
        assert!(result.backup_path.is_some());
        let saved = fs::read_to_string(&path).await.unwrap();
        assert!(saved.contains("pdf_dir = \"D:/PrintDogOut\""));
        assert!(saved.contains("log_dir = \"D:/PrintDogLogs\""));
        assert!(saved.contains("retention_days = 1"));
        let _ = fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn save_webhook_patch_sets_url_and_keeps_existing_secret_when_blank() {
        let dir = std::env::temp_dir().join(format!("printdog-admin-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("printdog.toml");
        let mut config = Config::default();
        config.webhook.signing_secret = Some("existing-secret".to_string());
        fs::write(&path, toml::to_string_pretty(&config).unwrap())
            .await
            .unwrap();

        let result = save_webhook_patch(
            &path,
            WebhookConfigPatch {
                url: Some(" https://client.example.com/printdog/callback ".to_string()),
                // Blank secret must not wipe the configured one.
                signing_secret: Some("   ".to_string()),
            },
        )
        .await
        .unwrap();

        assert!(result.backup_path.is_some());
        let saved = fs::read_to_string(&path).await.unwrap();
        assert!(saved.contains("url = \"https://client.example.com/printdog/callback\""));
        assert!(saved.contains("signing_secret = \"existing-secret\""));
        let _ = fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn save_webhook_patch_rejects_invalid_url_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("printdog-admin-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("printdog.toml");
        let original = toml::to_string_pretty(&Config::default()).unwrap();
        fs::write(&path, &original).await.unwrap();

        let result = save_webhook_patch(
            &path,
            WebhookConfigPatch {
                url: Some("ftp://example.com/hook".to_string()),
                signing_secret: None,
            },
        )
        .await;

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).await.unwrap(), original);
        let _ = fs::remove_dir_all(dir).await;
    }
}
