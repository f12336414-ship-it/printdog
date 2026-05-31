use crate::config::Config;
use crate::db::Db;
use crate::models::{Job, JobStatus, WebhookDeliveryRecord, WebhookOutboxItem};
use anyhow::{Context, Result, anyhow};
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::FutureExt;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use reqwest::Client;
use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;
use serde::Serialize;
use sha2::Sha256;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;

const MAX_WEBHOOK_RESPONSE_BODY_BYTES: usize = 4096;

pub async fn enqueue_terminal_delivery(db: Db, config: Arc<Config>, job: Job) -> Result<()> {
    if !job.status.is_terminal() {
        return Ok(());
    }

    enqueue_status_delivery(db, config, job.status.as_str(), job).await
}

pub async fn enqueue_needs_attention_delivery(db: Db, config: Arc<Config>, job: Job) -> Result<()> {
    if job.status != JobStatus::NeedsAttention {
        return Ok(());
    }

    enqueue_status_delivery(db, config, "needs_attention", job).await
}

async fn enqueue_status_delivery(db: Db, config: Arc<Config>, event: &str, job: Job) -> Result<()> {
    let (url, allow_internal_hosts) = if let Some(url) = job.webhook_url.clone() {
        (validate_webhook_url(&url)?, false)
    } else if let Some(url) = config.webhook.url.clone() {
        (validate_configured_webhook_url(&url)?, true)
    } else {
        return Ok(());
    };
    let event = event.to_string();
    let payload = WebhookPayload {
        event: event.clone(),
        job: job.clone(),
    };
    let payload_json = serde_json::to_string(&payload)?;
    let job_id = job.id.clone();
    let max_attempts = config.webhook.max_attempts.max(1);

    db.blocking(move |db| {
        db.enqueue_webhook_outbox(
            &job_id,
            &event,
            &url,
            allow_internal_hosts,
            &payload_json,
            max_attempts,
        )
    })
    .await
}

pub fn spawn_outbox_worker(db: Db, config: Arc<Config>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let clients = match WebhookClients::new(&config) {
            Ok(clients) => clients,
            Err(err) => {
                tracing::error!(error = %err, "webhook outbox worker failed to start");
                return;
            }
        };
        loop {
            let result = AssertUnwindSafe(deliver_due(&clients, db.clone(), config.clone()))
                .catch_unwind()
                .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(err)) => tracing::warn!(error = %err, "webhook outbox tick failed"),
                Err(_) => tracing::error!("webhook outbox tick panicked; restarting loop"),
            }
            sleep(Duration::from_millis(
                config.webhook.poll_interval_ms.max(250),
            ))
            .await;
        }
    })
}

struct WebhookClients {
    strict: Client,
    allow_internal: Client,
}

impl WebhookClients {
    fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            strict: webhook_client(config, HostPolicy::RejectInternal)?,
            allow_internal: webhook_client(config, HostPolicy::AllowInternal)?,
        })
    }

    fn for_item(&self, item: &WebhookOutboxItem) -> &Client {
        if item.allow_internal_hosts {
            &self.allow_internal
        } else {
            &self.strict
        }
    }
}

fn webhook_client(config: &Config, host_policy: HostPolicy) -> Result<Client> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(config.webhook.timeout_secs.max(1)))
        .redirect(Policy::none());
    if matches!(host_policy, HostPolicy::RejectInternal) {
        builder = builder.dns_resolver(Arc::new(RejectInternalResolver));
    }
    builder.build().context("failed to build webhook client")
}

async fn deliver_due(clients: &WebhookClients, db: Db, config: Arc<Config>) -> Result<()> {
    let batch_size = config.webhook.batch_size;
    let items = db
        .blocking(move |db| db.due_webhook_outbox(batch_size))
        .await?;
    if items.is_empty() {
        return Ok(());
    }

    for item in items {
        let client = clients.for_item(&item);
        if let Err(err) = deliver_item(client, db.clone(), config.clone(), item).await {
            tracing::warn!(error = %err, "webhook delivery item failed");
        }
    }

    Ok(())
}

async fn deliver_item(
    client: &Client,
    db: Db,
    config: Arc<Config>,
    item: WebhookOutboxItem,
) -> Result<()> {
    let attempt = item.attempts + 1;
    let mut request = client
        .post(&item.url)
        .header(CONTENT_TYPE, "application/json")
        .body(item.payload_json.clone());
    if let Some(signature) = signature_header(&config, &item.payload_json) {
        request = request.header("X-Printdog-Signature", signature);
    }
    let result = request.send().await;
    let redacted_url = redact_url(&item.url);

    match result {
        Ok(response) => {
            let status = response.status();
            let body = read_limited_response_body(response, MAX_WEBHOOK_RESPONSE_BODY_BYTES).await;
            let success = status.is_success();
            let status_code = status.as_u16() as i64;

            let delivery = WebhookDeliveryRecord {
                job_id: item.job_id.clone(),
                event: item.event.clone(),
                url: redacted_url,
                attempt,
                status_code: Some(status_code),
                response_body: Some(body),
                error: None,
            };
            db.blocking(move |db| db.record_webhook_delivery(delivery))
                .await?;

            if success {
                db.blocking(move |db| db.mark_webhook_outbox_delivered(item.id))
                    .await?;
            } else {
                schedule_retry_or_fail(
                    db,
                    item,
                    attempt,
                    format!("webhook returned status {status_code}"),
                )
                .await?;
            }
        }
        Err(err) => {
            let error = redact_error_message(&err.to_string(), &item.url, err.url());
            let delivery = WebhookDeliveryRecord {
                job_id: item.job_id.clone(),
                event: item.event.clone(),
                url: redacted_url,
                attempt,
                status_code: None,
                response_body: None,
                error: Some(error.clone()),
            };
            db.blocking(move |db| db.record_webhook_delivery(delivery))
                .await?;
            schedule_retry_or_fail(db, item, attempt, error).await?;
        }
    }

    Ok(())
}

async fn schedule_retry_or_fail(
    db: Db,
    item: WebhookOutboxItem,
    attempt: i64,
    error: String,
) -> Result<()> {
    let max_attempts = item.max_attempts.max(1);
    if attempt >= max_attempts {
        db.blocking(move |db| db.mark_webhook_outbox_failed(item.id, attempt, &error))
            .await?;
        return Ok(());
    }

    let next_attempt_at =
        Utc::now() + ChronoDuration::seconds(backoff_secs(attempt) + jitter_secs(item.id, attempt));
    db.blocking(move |db| db.mark_webhook_outbox_retry(item.id, attempt, next_attempt_at, &error))
        .await
}

#[derive(Debug, Serialize)]
struct WebhookPayload {
    event: String,
    job: Job,
}

fn backoff_secs(attempt: i64) -> i64 {
    2_i64.pow(attempt.clamp(1, 6) as u32)
}

fn jitter_secs(item_id: i64, attempt: i64) -> i64 {
    let base = backoff_secs(attempt).max(1);
    let mut hasher = DefaultHasher::new();
    item_id.hash(&mut hasher);
    attempt.hash(&mut hasher);
    (hasher.finish() % base as u64) as i64
}

pub fn validate_webhook_url(value: &str) -> Result<String> {
    validate_webhook_url_with_host_policy(value, HostPolicy::RejectInternal)
}

pub fn validate_configured_webhook_url(value: &str) -> Result<String> {
    validate_webhook_url_with_host_policy(value, HostPolicy::AllowInternal)
}

#[derive(Clone, Copy)]
enum HostPolicy {
    RejectInternal,
    AllowInternal,
}

fn validate_webhook_url_with_host_policy(value: &str, host_policy: HostPolicy) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("webhook URL is empty"));
    }
    let mut url = Url::parse(trimmed).context("invalid webhook URL")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(anyhow!("webhook URL must use http or https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(anyhow!("webhook URL must not include userinfo credentials"));
    }
    if url.query().is_some() {
        return Err(anyhow!(
            "webhook URL query strings are not accepted; use X-Printdog-Signature for authentication"
        ));
    }
    let Some(host) = url.host_str() else {
        return Err(anyhow!("webhook URL must include a host"));
    };
    if matches!(host_policy, HostPolicy::RejectInternal) {
        let lower_host = host.to_ascii_lowercase();
        if lower_host == "localhost" || lower_host.ends_with(".localhost") {
            return Err(anyhow!("webhook URL host must not be localhost"));
        }
    }
    let host_for_ip = host.trim_start_matches('[').trim_end_matches(']');
    if matches!(host_policy, HostPolicy::RejectInternal)
        && let Ok(addr) = host_for_ip.parse::<IpAddr>()
    {
        if ip_addr_is_forbidden(addr) {
            return Err(anyhow!(
                "webhook URL host must not be loopback, private, link-local, or otherwise internal"
            ));
        }
    }
    url.set_fragment(None);
    Ok(url.to_string())
}

async fn read_limited_response_body(response: reqwest::Response, max_bytes: usize) -> String {
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            break;
        };
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = remaining.min(chunk.len());
        out.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn signature_header(config: &Config, payload: &str) -> Option<String> {
    let secret = config
        .webhook
        .signing_secret
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let timestamp = Utc::now().timestamp();
    let signed_payload = format!("{timestamp}.{payload}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    mac.update(signed_payload.as_bytes());
    let digest = mac.finalize().into_bytes();
    Some(format!("t={timestamp},v1={}", hex_lower(&digest)))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn redact_url(value: &str) -> String {
    let Ok(mut url) = Url::parse(value) else {
        return "<invalid webhook url>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        url.set_query(Some("<redacted>"));
    }
    url.to_string()
}

fn redact_error_message(error: &str, request_url: &str, error_url: Option<&Url>) -> String {
    let mut redacted = error.to_string();
    let mut candidates = vec![(request_url.to_string(), redact_url(request_url))];
    if let Ok(parsed) = Url::parse(request_url) {
        candidates.push((parsed.to_string(), redact_url(parsed.as_str())));
    }
    if let Some(error_url) = error_url {
        candidates.push((error_url.to_string(), redact_url(error_url.as_str())));
    }
    for (needle, replacement) in candidates {
        if !needle.is_empty() {
            redacted = redacted.replace(&needle, &replacement);
        }
    }
    redacted
}

struct RejectInternalResolver;

impl Resolve for RejectInternalResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?
                .collect::<Vec<_>>();
            if addrs.is_empty() {
                return Err(dns_error(format!(
                    "webhook host {host} resolved to no addresses"
                )));
            }
            if let Some(addr) = addrs.iter().find(|addr| ip_addr_is_forbidden(addr.ip())) {
                return Err(dns_error(format!(
                    "webhook host {host} resolved to forbidden address {}",
                    addr.ip()
                )));
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn dns_error(message: String) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        message,
    ))
}

fn ip_addr_is_forbidden(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(addr) => ipv4_is_forbidden(addr),
        IpAddr::V6(addr) => ipv6_is_forbidden(addr),
    }
}

fn ipv4_is_forbidden(addr: Ipv4Addr) -> bool {
    addr.is_loopback()
        || addr.is_private()
        || addr.is_link_local()
        || ipv4_is_shared(addr)
        || addr.is_broadcast()
        || addr.is_documentation()
        || addr.is_unspecified()
        || addr.is_multicast()
}

fn ipv6_is_forbidden(addr: Ipv6Addr) -> bool {
    if addr.is_loopback()
        || addr.is_unspecified()
        || addr.is_unique_local()
        || addr.is_unicast_link_local()
        || addr.is_multicast()
    {
        return true;
    }
    if let Some(mapped) = addr.to_ipv4_mapped() {
        return ipv4_is_forbidden(mapped);
    }
    if let Some(compatible) = ipv6_to_ipv4_compatible(addr) {
        return ipv4_is_forbidden(compatible);
    }
    false
}

fn ipv4_is_shared(addr: Ipv4Addr) -> bool {
    let [first, second, _, _] = addr.octets();
    first == 100 && (second & 0b1100_0000) == 0b0100_0000
}

fn ipv6_to_ipv4_compatible(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let segments = addr.segments();
    if !segments[..6].iter().all(|segment| *segment == 0) {
        return None;
    }
    let [a, b] = segments[6].to_be_bytes();
    let [c, d] = segments[7].to_be_bytes();
    Some(Ipv4Addr::new(a, b, c, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_rejects_internal_targets_and_credentials() {
        for url in [
            "http://127.0.0.1/hook",
            "http://10.0.0.1/hook",
            "http://100.64.0.1/hook",
            "http://169.254.169.254/latest/meta-data",
            "http://[::1]/hook",
            "http://[::ffff:127.0.0.1]/hook",
            "http://[::ffff:10.0.0.1]/hook",
            "http://[::ffff:169.254.169.254]/hook",
            "http://user:pass@example.com/hook",
            "http://example.com/hook?token=secret",
        ] {
            assert!(validate_webhook_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn webhook_url_accepts_public_http_hosts() {
        assert_eq!(
            validate_webhook_url("https://example.com/hook").unwrap(),
            "https://example.com/hook"
        );
    }

    #[test]
    fn ip_forbidden_checks_cover_mapped_and_shared_ranges() {
        assert!(ipv6_is_forbidden("::ffff:127.0.0.1".parse().unwrap()));
        assert!(ipv6_is_forbidden("::ffff:169.254.169.254".parse().unwrap()));
        assert!(ipv6_is_forbidden("::ffff:10.0.0.1".parse().unwrap()));
        assert!(ipv6_is_forbidden("::10.0.0.1".parse().unwrap()));
        assert!(ipv4_is_forbidden("100.64.0.1".parse().unwrap()));
        assert!(ipv4_is_forbidden("100.127.255.255".parse().unwrap()));
        assert!(!ipv4_is_forbidden("100.128.0.1".parse().unwrap()));
    }

    #[test]
    fn configured_webhook_url_allows_operator_owned_internal_hosts() {
        assert_eq!(
            validate_configured_webhook_url("http://10.0.0.5/hook").unwrap(),
            "http://10.0.0.5/hook"
        );
        assert_eq!(
            validate_configured_webhook_url("http://127.0.0.1/hook").unwrap(),
            "http://127.0.0.1/hook"
        );
    }

    #[test]
    fn signature_header_uses_configured_secret() {
        let mut config = Config::default();
        config.webhook.signing_secret = Some("secret".to_string());

        let header = signature_header(&config, "{}").unwrap();

        assert!(header.starts_with("t="));
        assert!(header.contains(",v1="));
    }

    #[test]
    fn signature_header_does_not_reuse_api_token() {
        let mut config = Config::default();
        config.security.api_token = Some("api-token".to_string());

        assert!(signature_header(&config, "{}").is_none());
    }

    #[test]
    fn redact_error_message_handles_normalized_reqwest_url() {
        let error_url = Url::parse("https://example.com:8443/hook?token=secret").unwrap();
        let message = "error sending request for url (https://example.com:8443/hook?token=secret)";

        let redacted = redact_error_message(
            message,
            "https://example.com/hook?token=secret",
            Some(&error_url),
        );

        assert!(!redacted.contains("token=secret"));
        assert!(redacted.contains("https://example.com:8443/hook?"));
    }

    #[tokio::test]
    async fn enqueue_needs_attention_delivery_uses_needs_attention_event() {
        let db_path =
            std::env::temp_dir().join(format!("printdog-webhook-{}.redb", uuid::Uuid::new_v4()));
        let db = Db::open(&db_path).unwrap();
        let mut config = Config::default();
        config.webhook.url = Some("https://example.com/hook".to_string());
        let now = Utc::now();
        let job = Job {
            id: "job_attention".to_string(),
            name: None,
            printer: "default".to_string(),
            status: JobStatus::NeedsAttention,
            original_filename: Some("input.pdf".to_string()),
            file_path: "data/files/jobs/job_attention/input.pdf".to_string(),
            metadata_path: "data/files/jobs/job_attention/metadata.json".to_string(),
            content_type: Some("application/pdf".to_string()),
            size_bytes: 4,
            idempotency_key: None,
            webhook_url: None,
            attempts: 1,
            max_attempts: 3,
            last_error: Some("print command may still be active".to_string()),
            created_at: now,
            updated_at: now,
            queued_at: None,
            started_at: Some(now),
            completed_at: None,
            canceled_at: None,
            storage_mode: crate::models::default_storage_mode(),
            output_path: None,
            output_filename: None,
            output_sha256: None,
            previous_output_exists: None,
            previous_output_size_bytes: None,
            previous_output_sha256: None,
            previous_output_modified_at: None,
            source_job_name: None,
            source_document_name: None,
        };

        enqueue_needs_attention_delivery(db.clone(), Arc::new(config), job)
            .await
            .unwrap();

        let items = db.due_webhook_outbox(10).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].event, "needs_attention");
        assert!(
            items[0]
                .payload_json
                .contains("\"event\":\"needs_attention\"")
        );

        drop(db);
        let _ = std::fs::remove_file(db_path);
    }
}
