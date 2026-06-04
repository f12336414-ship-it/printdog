mod config_store;
mod log_store;

use crate::api::AppState;
use axum::extract::multipart::Field;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

const MAX_REDB_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin", get(index))
        .route("/admin/", get(index))
        .route("/admin/api/status", get(status))
        .route("/admin/api/config", get(read_config).put(save_raw_config))
        .route("/admin/api/config/capture", put(save_capture_config))
        .route("/admin/api/config/webhook", put(save_webhook_config))
        .route("/admin/api/logs", get(query_logs))
        .route("/admin/api/logs/redb-file", post(upload_redb_logs))
}

async fn index() -> Html<&'static str> {
    Html(include_str!("index.html"))
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AdminStatus>, AdminError> {
    require_admin_access(&state, &headers, false)?;
    Ok(Json(AdminStatus {
        version: env!("CARGO_PKG_VERSION"),
        config_path: state.config_path.display().to_string(),
        server_host: state.config.server.host.clone(),
        server_port: state.config.server.port,
        auth_required: state.config.security.require_auth,
        safe_for_unauthenticated_admin: is_loopback_host(&state.config.server.host),
    }))
}

async fn read_config(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<config_store::ConfigDocument>, AdminError> {
    require_admin_access(&state, &headers, false)?;
    Ok(Json(
        config_store::read_document(&state.config_path)
            .await
            .map_err(AdminError::internal)?,
    ))
}

async fn save_raw_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SaveRawConfigRequest>,
) -> Result<Json<config_store::SaveResult>, AdminError> {
    require_admin_access(&state, &headers, true)?;
    Ok(Json(
        config_store::save_raw(&state.config_path, &request.toml)
            .await
            .map_err(AdminError::bad_request)?,
    ))
}

async fn save_capture_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<config_store::CaptureConfigPatch>,
) -> Result<Json<config_store::SaveResult>, AdminError> {
    require_admin_access(&state, &headers, true)?;
    Ok(Json(
        config_store::save_capture_patch(&state.config_path, request)
            .await
            .map_err(AdminError::bad_request)?,
    ))
}

async fn save_webhook_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<config_store::WebhookConfigPatch>,
) -> Result<Json<config_store::SaveResult>, AdminError> {
    require_admin_access(&state, &headers, true)?;
    Ok(Json(
        config_store::save_webhook_patch(&state.config_path, request)
            .await
            .map_err(AdminError::bad_request)?,
    ))
}

async fn query_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LogQuery>,
) -> Result<Json<log_store::LogQueryResult>, AdminError> {
    require_admin_access(&state, &headers, false)?;
    Ok(Json(
        log_store::query_logs(
            state.db.clone(),
            &state.config_path,
            state.config.as_ref(),
            &query.source.unwrap_or_else(|| "daemon".to_string()),
            query.offset.unwrap_or(0),
            query.lines.unwrap_or(200),
            query.q.as_deref(),
        )
        .await
        .map_err(AdminError::bad_request)?,
    ))
}

async fn upload_redb_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<log_store::LogQueryResult>, AdminError> {
    require_admin_access(&state, &headers, true)?;

    let mut lines = 200;
    let mut offset = 0;
    let mut query = None::<String>;
    let mut uploaded_path = None::<PathBuf>;
    let mut uploaded_name = "uploaded.redb".to_string();

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(AdminError::bad_request)?
    {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                if uploaded_path.is_some() {
                    return Err(AdminError::bad_request(
                        "only one redb file can be uploaded",
                    ));
                }
                uploaded_name = sanitize_upload_name(field.file_name());
                let temp_path = std::env::temp_dir()
                    .join(format!("printdog-admin-redb-{}.redb", uuid::Uuid::new_v4()));
                if let Err(err) = save_redb_upload(field, &temp_path).await {
                    let _ = tokio::fs::remove_file(&temp_path).await;
                    return Err(err);
                }
                uploaded_path = Some(temp_path);
            }
            "lines" => {
                let value = field.text().await.map_err(AdminError::bad_request)?;
                lines = parse_non_negative_usize(&value, "lines")?;
            }
            "offset" => {
                let value = field.text().await.map_err(AdminError::bad_request)?;
                offset = parse_non_negative_usize(&value, "offset")?;
            }
            "q" => {
                let value = field.text().await.map_err(AdminError::bad_request)?;
                let value = value.trim().to_string();
                if !value.is_empty() {
                    query = Some(value);
                }
            }
            _ => {}
        }
    }

    let path = uploaded_path.ok_or_else(|| AdminError::bad_request("missing redb file"))?;
    let result =
        log_store::query_redb_path_logs(&path, &uploaded_name, offset, lines, query.as_deref())
            .await
            .map_err(AdminError::bad_request);
    let _ = tokio::fs::remove_file(&path).await;

    Ok(Json(result?))
}

async fn save_redb_upload(mut field: Field<'_>, path: &Path) -> Result<u64, AdminError> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(AdminError::internal)?;
    let mut size = 0_u64;
    while let Some(chunk) = field.chunk().await.map_err(AdminError::bad_request)? {
        size += chunk.len() as u64;
        if size > MAX_REDB_UPLOAD_BYTES {
            return Err(AdminError::bad_request(format!(
                "redb file is too large; limit is {MAX_REDB_UPLOAD_BYTES} bytes"
            )));
        }
        file.write_all(&chunk).await.map_err(AdminError::internal)?;
    }
    file.flush().await.map_err(AdminError::internal)?;
    Ok(size)
}

fn sanitize_upload_name(file_name: Option<&str>) -> String {
    let name = file_name
        .and_then(|value| Path::new(value).file_name())
        .and_then(|value| value.to_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("uploaded.redb");
    name.chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => ch,
        })
        .collect()
}

fn parse_non_negative_usize(value: &str, field_name: &str) -> Result<usize, AdminError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(0);
    }
    value.parse::<usize>().map_err(|_| {
        AdminError::bad_request(format!("{field_name} must be a non-negative integer"))
    })
}

fn require_admin_access(
    state: &AppState,
    headers: &HeaderMap,
    mutation: bool,
) -> Result<(), AdminError> {
    if mutation {
        let marker = headers
            .get("x-printdog-admin")
            .and_then(|value| value.to_str().ok());
        if marker != Some("1") {
            return Err(AdminError::forbidden("missing x-printdog-admin header"));
        }
    }

    if !is_loopback_host(&state.config.server.host) && !state.config.security.require_auth {
        return Err(AdminError::forbidden(
            "admin endpoints require security.require_auth=true when server.host is not loopback",
        ));
    }

    if !state.config.security.require_auth {
        return Ok(());
    }

    let expected = state
        .config
        .security
        .api_token
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AdminError::internal("authentication is not configured"))?;
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);
    let api_key = headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim);
    if bearer == Some(expected) || api_key == Some(expected) {
        Ok(())
    } else {
        Err(AdminError::unauthorized("missing or invalid API token"))
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host.trim(), "127.0.0.1" | "localhost" | "::1")
}

#[derive(Debug, Serialize)]
struct AdminStatus {
    version: &'static str,
    config_path: String,
    server_host: String,
    server_port: u16,
    auth_required: bool,
    safe_for_unauthenticated_admin: bool,
}

#[derive(Debug, Deserialize)]
struct SaveRawConfigRequest {
    toml: String,
}

#[derive(Debug, Deserialize)]
struct LogQuery {
    source: Option<String>,
    lines: Option<usize>,
    offset: Option<usize>,
    q: Option<String>,
}

#[derive(Debug)]
struct AdminError {
    status: StatusCode,
    message: String,
}

impl AdminError {
    fn bad_request(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: error.to_string(),
        }
    }

    fn forbidden(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            message: error.to_string(),
        }
    }

    fn unauthorized(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: error.to_string(),
        }
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: error.to_string(),
        }
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        let body = Json(json!({
            "error": {
                "message": self.message
            }
        }));
        (self.status, body).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection_is_strict() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("0.0.0.0"));
    }
}
