use crate::config::PrinterConfig;
#[cfg(test)]
use crate::models::CreateLogRecord;
use crate::models::{
    CreateCaptureJobRecord, CreateJobRecord, Job, JobEvent, JobStatus, LogRecord, Printer,
    WebhookDeliveryRecord, WebhookOutboxItem, format_time, now,
};
use anyhow::{Context, Result, anyhow};
use chrono::{Duration as ChronoDuration, Utc};
use redb::{Database, DatabaseError, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const SEQUENCES: TableDefinition<&str, u64> = TableDefinition::new("sequences");
const JOBS: TableDefinition<&str, &[u8]> = TableDefinition::new("jobs");
const JOBS_BY_CREATED: TableDefinition<&str, &str> = TableDefinition::new("jobs_by_created");
const JOBS_BY_STATUS_CREATED: TableDefinition<&str, &str> =
    TableDefinition::new("jobs_by_status_created");
const JOBS_BY_QUEUE: TableDefinition<&str, &str> = TableDefinition::new("jobs_by_queue");
const JOBS_BY_TERMINAL_UPDATED: TableDefinition<&str, &str> =
    TableDefinition::new("jobs_by_terminal_updated");
const JOBS_BY_IN_FLIGHT_UPDATED: TableDefinition<&str, &str> =
    TableDefinition::new("jobs_by_in_flight_updated");
const IDEMPOTENCY_KEYS: TableDefinition<&str, &str> = TableDefinition::new("idempotency_keys");
const EVENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("events");
const EVENTS_BY_JOB: TableDefinition<&str, u64> = TableDefinition::new("events_by_job");
const LOGS: TableDefinition<u64, &[u8]> = TableDefinition::new("logs");
const LOGS_BY_SOURCE_CREATED: TableDefinition<&str, u64> =
    TableDefinition::new("logs_by_source_created");
const PRINTERS: TableDefinition<&str, &[u8]> = TableDefinition::new("printers");
const WEBHOOK_OUTBOX: TableDefinition<u64, &[u8]> = TableDefinition::new("webhook_outbox");
const WEBHOOK_OUTBOX_BY_JOB: TableDefinition<&str, u64> =
    TableDefinition::new("webhook_outbox_by_job");
const WEBHOOK_DUE: TableDefinition<&str, u64> = TableDefinition::new("webhook_due");
const WEBHOOK_DELIVERIES: TableDefinition<u64, &[u8]> = TableDefinition::new("webhook_deliveries");
const WEBHOOK_DELIVERIES_BY_JOB: TableDefinition<&str, u64> =
    TableDefinition::new("webhook_deliveries_by_job");
const ATTEMPTS: TableDefinition<u64, &[u8]> = TableDefinition::new("job_attempts");
const ATTEMPTS_BY_JOB: TableDefinition<&str, u64> = TableDefinition::new("attempts_by_job");
const SCHEMA_VERSION: &str = "2";
const DERIVED_INDEXES_VERSION: &str = "4";

#[derive(Clone)]
pub struct Db {
    backend: Arc<dyn DbBackend>,
}

#[derive(Debug, Clone, Default)]
pub struct StaleRecovery {
    pub recovered: usize,
    pub needs_attention: Vec<Job>,
}

#[derive(Debug, Clone, Default)]
pub struct LogPage {
    pub logs: Vec<LogRecord>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub has_more: bool,
}

trait DbBackend: Send + Sync {
    fn seed_printers(&self, printers: &[PrinterConfig]) -> Result<()>;
    fn upsert_printer(
        &self,
        name: &str,
        driver: &str,
        uri: Option<&str>,
        enabled: bool,
    ) -> Result<()>;
    fn require_enabled_printer(&self, name: &str) -> Result<()>;
    fn create_job(&self, record: CreateJobRecord) -> Result<Job>;
    fn create_completed_capture_job(&self, record: CreateCaptureJobRecord) -> Result<Job>;
    fn find_job_by_idempotency_key(&self, key: &str) -> Result<Option<Job>>;
    fn get_job(&self, id: &str) -> Result<Job>;
    fn list_jobs(&self, status: Option<JobStatus>, limit: usize) -> Result<Vec<Job>>;
    fn list_events(&self, job_id: &str) -> Result<Vec<JobEvent>>;
    #[cfg(test)]
    fn insert_log(&self, record: CreateLogRecord) -> Result<LogRecord>;
    fn list_logs_page(
        &self,
        source: &str,
        offset: usize,
        limit: usize,
        query: Option<&str>,
    ) -> Result<LogPage>;
    #[cfg(test)]
    fn prune_logs(
        &self,
        cutoff: chrono::DateTime<Utc>,
        max_records: usize,
        limit: usize,
    ) -> Result<usize>;
    fn list_printers(&self) -> Result<Vec<Printer>>;
    fn terminal_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>>;
    fn needs_attention_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>>;
    fn delete_job(&self, job_id: &str) -> Result<()>;
    fn cancel_job(&self, job_id: &str) -> Result<Job>;
    fn retry_job(&self, job_id: &str) -> Result<Job>;
    fn recover_stale_jobs(&self, processing_timeout_secs: i64) -> Result<StaleRecovery>;
    fn queued_jobs(&self, limit: usize) -> Result<Vec<Job>>;
    fn claim_job(&self, job_id: &str) -> Result<Option<Job>>;
    fn complete_job(&self, job: &Job) -> Result<Option<Job>>;
    fn cancel_current_attempt(&self, job_id: &str) -> Result<()>;
    fn fail_or_retry_job(&self, job: &Job, error: &str) -> Result<Option<Job>>;
    fn mark_dispatching(&self, job_id: &str) -> Result<Option<Job>>;
    fn mark_printing(&self, job_id: &str) -> Result<Option<Job>>;
    fn record_webhook_delivery(&self, delivery: WebhookDeliveryRecord) -> Result<()>;
    fn enqueue_webhook_outbox(
        &self,
        job_id: &str,
        event: &str,
        url: &str,
        allow_internal_hosts: bool,
        payload_json: &str,
        max_attempts: i64,
    ) -> Result<()>;
    fn due_webhook_outbox(&self, limit: usize) -> Result<Vec<WebhookOutboxItem>>;
    fn mark_webhook_outbox_delivered(&self, id: i64) -> Result<()>;
    fn mark_webhook_outbox_retry(
        &self,
        id: i64,
        attempts: i64,
        next_attempt_at: chrono::DateTime<Utc>,
        error: &str,
    ) -> Result<()>;
    fn mark_webhook_outbox_failed(&self, id: i64, attempts: i64, error: &str) -> Result<()>;
}

impl Db {
    pub async fn blocking<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Db) -> Result<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || operation(db))
            .await
            .context("database task failed")?
    }

    pub fn open(path: &Path) -> Result<Self> {
        static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<dyn DbBackend>>>> = OnceLock::new();

        let key = database_registry_key(path)?;
        let registry = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
        let mut registry = registry
            .lock()
            .map_err(|err| anyhow!("database registry lock poisoned: {err}"))?;
        if let Some(backend) = registry.get(&key).and_then(Weak::upgrade) {
            return Ok(Self { backend });
        }

        let backend: Arc<dyn DbBackend> = Arc::new(RedbBackend::open(&key)?);
        registry.insert(key, Arc::downgrade(&backend));
        Ok(Self { backend })
    }

    pub fn seed_printers(&self, printers: &[PrinterConfig]) -> Result<()> {
        self.backend.seed_printers(printers)
    }

    #[cfg(test)]
    pub fn upsert_printer(
        &self,
        name: &str,
        driver: &str,
        uri: Option<&str>,
        enabled: bool,
    ) -> Result<()> {
        self.backend.upsert_printer(name, driver, uri, enabled)
    }

    pub fn require_enabled_printer(&self, name: &str) -> Result<()> {
        self.backend.require_enabled_printer(name)
    }

    pub fn create_job(&self, record: CreateJobRecord) -> Result<Job> {
        self.backend.create_job(record)
    }

    pub fn create_completed_capture_job(&self, record: CreateCaptureJobRecord) -> Result<Job> {
        self.backend.create_completed_capture_job(record)
    }

    pub fn find_job_by_idempotency_key(&self, key: &str) -> Result<Option<Job>> {
        self.backend.find_job_by_idempotency_key(key)
    }

    pub fn get_job(&self, id: &str) -> Result<Job> {
        self.backend.get_job(id)
    }

    pub fn list_jobs(&self, status: Option<JobStatus>, limit: usize) -> Result<Vec<Job>> {
        self.backend.list_jobs(status, limit)
    }

    pub fn list_events(&self, job_id: &str) -> Result<Vec<JobEvent>> {
        self.backend.list_events(job_id)
    }

    #[cfg(test)]
    pub fn insert_log(&self, record: CreateLogRecord) -> Result<LogRecord> {
        self.backend.insert_log(record)
    }

    pub fn list_logs_page(
        &self,
        source: &str,
        offset: usize,
        limit: usize,
        query: Option<&str>,
    ) -> Result<LogPage> {
        self.backend.list_logs_page(source, offset, limit, query)
    }

    pub fn list_printers(&self) -> Result<Vec<Printer>> {
        self.backend.list_printers()
    }

    pub fn terminal_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>> {
        self.backend.terminal_jobs_older_than(cutoff, limit)
    }

    pub fn needs_attention_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>> {
        self.backend.needs_attention_jobs_older_than(cutoff, limit)
    }

    pub fn delete_job(&self, job_id: &str) -> Result<()> {
        self.backend.delete_job(job_id)
    }

    pub fn cancel_job(&self, job_id: &str) -> Result<Job> {
        self.backend.cancel_job(job_id)
    }

    pub fn retry_job(&self, job_id: &str) -> Result<Job> {
        self.backend.retry_job(job_id)
    }

    pub fn recover_stale_jobs(&self, processing_timeout_secs: i64) -> Result<StaleRecovery> {
        self.backend.recover_stale_jobs(processing_timeout_secs)
    }

    pub fn queued_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        self.backend.queued_jobs(limit)
    }

    pub fn claim_job(&self, job_id: &str) -> Result<Option<Job>> {
        self.backend.claim_job(job_id)
    }

    pub fn complete_job(&self, job: &Job) -> Result<Option<Job>> {
        self.backend.complete_job(job)
    }

    pub fn cancel_current_attempt(&self, job_id: &str) -> Result<()> {
        self.backend.cancel_current_attempt(job_id)
    }

    pub fn fail_or_retry_job(&self, job: &Job, error: &str) -> Result<Option<Job>> {
        self.backend.fail_or_retry_job(job, error)
    }

    pub fn mark_dispatching(&self, job_id: &str) -> Result<Option<Job>> {
        self.backend.mark_dispatching(job_id)
    }

    pub fn mark_printing(&self, job_id: &str) -> Result<Option<Job>> {
        self.backend.mark_printing(job_id)
    }

    pub fn record_webhook_delivery(&self, delivery: WebhookDeliveryRecord) -> Result<()> {
        self.backend.record_webhook_delivery(delivery)
    }

    pub fn enqueue_webhook_outbox(
        &self,
        job_id: &str,
        event: &str,
        url: &str,
        allow_internal_hosts: bool,
        payload_json: &str,
        max_attempts: i64,
    ) -> Result<()> {
        self.backend.enqueue_webhook_outbox(
            job_id,
            event,
            url,
            allow_internal_hosts,
            payload_json,
            max_attempts,
        )
    }

    pub fn due_webhook_outbox(&self, limit: usize) -> Result<Vec<WebhookOutboxItem>> {
        self.backend.due_webhook_outbox(limit)
    }

    pub fn mark_webhook_outbox_delivered(&self, id: i64) -> Result<()> {
        self.backend.mark_webhook_outbox_delivered(id)
    }

    pub fn mark_webhook_outbox_retry(
        &self,
        id: i64,
        attempts: i64,
        next_attempt_at: chrono::DateTime<Utc>,
        error: &str,
    ) -> Result<()> {
        self.backend
            .mark_webhook_outbox_retry(id, attempts, next_attempt_at, error)
    }

    pub fn mark_webhook_outbox_failed(&self, id: i64, attempts: i64, error: &str) -> Result<()> {
        self.backend.mark_webhook_outbox_failed(id, attempts, error)
    }
}

struct RedbBackend {
    db: Database,
    write_lock: Mutex<()>,
}

impl RedbBackend {
    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create database dir {}", parent.display()))?;
        }
        let db = if path.exists() {
            Database::open(path)
        } else {
            Database::create(path)
        }
        .or_else(|mut err| {
            for _ in 0..5 {
                match err {
                    DatabaseError::DatabaseAlreadyOpen => {}
                    _ => return Err(err),
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                match if path.exists() {
                    Database::open(path)
                } else {
                    Database::create(path)
                } {
                    Ok(db) => return Ok(db),
                    Err(next_err) => err = next_err,
                }
            }
            Err(err)
        })
        .with_context(|| format!("failed to open redb database {}", path.display()))?;
        let backend = Self {
            db,
            write_lock: Mutex::new(()),
        };
        backend.initialize_schema()?;
        Ok(backend)
    }

    fn initialize_schema(&self) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        {
            tx.open_table(META)?;
            tx.open_table(SEQUENCES)?;
            tx.open_table(JOBS)?;
            tx.open_table(JOBS_BY_CREATED)?;
            tx.open_table(JOBS_BY_STATUS_CREATED)?;
            tx.open_table(JOBS_BY_QUEUE)?;
            tx.open_table(JOBS_BY_TERMINAL_UPDATED)?;
            tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED)?;
            tx.open_table(IDEMPOTENCY_KEYS)?;
            tx.open_table(EVENTS)?;
            tx.open_table(EVENTS_BY_JOB)?;
            tx.open_table(LOGS)?;
            tx.open_table(LOGS_BY_SOURCE_CREATED)?;
            tx.open_table(PRINTERS)?;
            tx.open_table(WEBHOOK_OUTBOX)?;
            tx.open_table(WEBHOOK_OUTBOX_BY_JOB)?;
            tx.open_table(WEBHOOK_DUE)?;
            tx.open_table(WEBHOOK_DELIVERIES)?;
            tx.open_table(WEBHOOK_DELIVERIES_BY_JOB)?;
            tx.open_table(ATTEMPTS)?;
            tx.open_table(ATTEMPTS_BY_JOB)?;
        }
        let derived_indexes_version = {
            let meta = tx.open_table(META)?;
            meta.get("derived_indexes_version")?
                .map(|value| value.value().to_string())
        };
        if derived_indexes_version.as_deref() != Some(DERIVED_INDEXES_VERSION) {
            Self::refresh_derived_indexes(&tx)?;
        }
        {
            let mut meta = tx.open_table(META)?;
            meta.insert("engine", "redb")?;
            meta.insert("schema_version", SCHEMA_VERSION)?;
            meta.insert("derived_indexes_version", DERIVED_INDEXES_VERSION)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn write_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.write_lock
            .lock()
            .map_err(|err| anyhow!("database write lock poisoned: {err}"))
    }

    fn insert_job_indexes(tx: &redb::WriteTransaction, job: &Job) -> Result<()> {
        {
            let mut table = tx.open_table(JOBS_BY_CREATED)?;
            let key = job_created_key(job);
            table.insert(key.as_str(), job.id.as_str())?;
        }
        {
            let mut table = tx.open_table(JOBS_BY_STATUS_CREATED)?;
            let key = job_status_created_key(job);
            table.insert(key.as_str(), job.id.as_str())?;
        }
        if job.status == JobStatus::Queued {
            let mut table = tx.open_table(JOBS_BY_QUEUE)?;
            let key = job_queue_key(job);
            table.insert(key.as_str(), job.id.as_str())?;
        }
        if job.status.is_terminal() {
            let mut table = tx.open_table(JOBS_BY_TERMINAL_UPDATED)?;
            let key = job_terminal_updated_key(job);
            table.insert(key.as_str(), job.id.as_str())?;
        }
        if is_in_flight_status(job.status) {
            let mut table = tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED)?;
            let key = job_in_flight_updated_key(job);
            table.insert(key.as_str(), job.id.as_str())?;
        }
        if let Some(key) = job.idempotency_key.as_deref() {
            let mut table = tx.open_table(IDEMPOTENCY_KEYS)?;
            table.insert(key, job.id.as_str())?;
        }
        Ok(())
    }

    fn remove_job_indexes(tx: &redb::WriteTransaction, job: &Job) -> Result<()> {
        {
            let mut table = tx.open_table(JOBS_BY_CREATED)?;
            let key = job_created_key(job);
            table.remove(key.as_str())?;
        }
        {
            let mut table = tx.open_table(JOBS_BY_STATUS_CREATED)?;
            let key = job_status_created_key(job);
            table.remove(key.as_str())?;
        }
        if job.status == JobStatus::Queued {
            let mut table = tx.open_table(JOBS_BY_QUEUE)?;
            let key = job_queue_key(job);
            table.remove(key.as_str())?;
        }
        if job.status.is_terminal() {
            let mut table = tx.open_table(JOBS_BY_TERMINAL_UPDATED)?;
            let key = job_terminal_updated_key(job);
            table.remove(key.as_str())?;
        }
        if is_in_flight_status(job.status) {
            let mut table = tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED)?;
            let key = job_in_flight_updated_key(job);
            table.remove(key.as_str())?;
        }
        if let Some(key) = job.idempotency_key.as_deref() {
            let mut table = tx.open_table(IDEMPOTENCY_KEYS)?;
            table.remove(key)?;
        }
        Ok(())
    }

    fn put_job(tx: &redb::WriteTransaction, job: &Job) -> Result<()> {
        let bytes = encode(job)?;
        let mut table = tx.open_table(JOBS)?;
        table.insert(job.id.as_str(), bytes.as_slice())?;
        Ok(())
    }

    #[cfg(test)]
    fn put_log(tx: &redb::WriteTransaction, log: &LogRecord) -> Result<()> {
        let bytes = encode(log)?;
        let mut table = tx.open_table(LOGS)?;
        table.insert(log.id as u64, bytes.as_slice())?;
        Ok(())
    }

    fn insert_log_indexes(tx: &redb::WriteTransaction, log: &LogRecord) -> Result<()> {
        let mut table = tx.open_table(LOGS_BY_SOURCE_CREATED)?;
        let key = log_source_created_key(log);
        table.insert(key.as_str(), log.id as u64)?;
        Ok(())
    }

    fn list_logs_window(
        &self,
        source: &str,
        offset: usize,
        limit: Option<usize>,
        query: Option<&str>,
    ) -> Result<LogPage> {
        let source = source.trim().to_ascii_lowercase();
        let all_sources = matches!(source.as_str(), "all" | "redb");
        let source = if all_sources {
            source
        } else {
            normalize_log_source(&source)
        };
        let needle = query
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_ascii_lowercase());
        let tx = self.db.begin_read()?;
        let table = tx.open_table(LOGS)?;
        let mut logs = Vec::new();
        let mut total = 0_usize;

        if all_sources {
            for row in table.iter()?.rev() {
                let log = decode::<LogRecord>(row?.1.value())?;
                if let Some(needle) = &needle
                    && !log_matches(&log, needle)
                {
                    continue;
                }
                let matched_index = total;
                total += 1;
                if matched_index < offset {
                    continue;
                }
                if let Some(limit) = limit
                    && logs.len() >= limit
                {
                    continue;
                }
                logs.push(log);
            }
        } else {
            let prefix = format!("{source}\0");
            let end = prefix_end(&prefix);
            let index = tx.open_table(LOGS_BY_SOURCE_CREATED)?;
            for row in index.range(prefix.as_str()..end.as_str())?.rev() {
                let id = row?.1.value();
                let Some(value) = table.get(id)? else {
                    continue;
                };
                let log = decode::<LogRecord>(value.value())?;
                if let Some(needle) = &needle
                    && !log_matches(&log, needle)
                {
                    continue;
                }
                let matched_index = total;
                total += 1;
                if matched_index < offset {
                    continue;
                }
                if let Some(limit) = limit
                    && logs.len() >= limit
                {
                    continue;
                }
                logs.push(log);
            }
        }

        logs.reverse();
        Ok(LogPage {
            logs,
            total,
            offset,
            limit: limit.unwrap_or(0),
            has_more: limit
                .map(|limit| total > offset.saturating_add(limit))
                .unwrap_or(false),
        })
    }

    fn refresh_derived_indexes(tx: &redb::WriteTransaction) -> Result<()> {
        clear_str_key_table(tx, JOBS_BY_CREATED)?;
        clear_str_key_table(tx, JOBS_BY_STATUS_CREATED)?;
        clear_str_key_table(tx, JOBS_BY_QUEUE)?;
        clear_str_key_table(tx, JOBS_BY_TERMINAL_UPDATED)?;
        clear_str_key_table(tx, JOBS_BY_IN_FLIGHT_UPDATED)?;
        clear_str_key_table(tx, IDEMPOTENCY_KEYS)?;
        clear_str_key_table(tx, LOGS_BY_SOURCE_CREATED)?;
        clear_str_key_table(tx, WEBHOOK_OUTBOX_BY_JOB)?;
        clear_str_key_table(tx, WEBHOOK_DUE)?;
        clear_str_key_table(tx, WEBHOOK_DELIVERIES_BY_JOB)?;
        clear_str_key_table(tx, ATTEMPTS_BY_JOB)?;

        let jobs = {
            let table = tx.open_table(JOBS)?;
            let mut jobs = Vec::new();
            for row in table.iter()? {
                jobs.push(decode::<Job>(row?.1.value())?);
            }
            jobs
        };
        for job in jobs {
            Self::insert_job_indexes(tx, &job)?;
        }

        let logs = {
            let table = tx.open_table(LOGS)?;
            let mut logs = Vec::new();
            for row in table.iter()? {
                logs.push(decode::<LogRecord>(row?.1.value())?);
            }
            logs
        };
        for log in logs {
            Self::insert_log_indexes(tx, &log)?;
        }

        let outbox = {
            let table = tx.open_table(WEBHOOK_OUTBOX)?;
            let mut outbox = Vec::new();
            for row in table.iter()? {
                outbox.push(decode::<WebhookOutboxRecord>(row?.1.value())?);
            }
            outbox
        };
        for item in outbox {
            insert_webhook_outbox_by_job(tx, &item)?;
            insert_webhook_due(tx, &item)?;
        }

        let deliveries = {
            let table = tx.open_table(WEBHOOK_DELIVERIES)?;
            let mut deliveries = Vec::new();
            for row in table.iter()? {
                deliveries.push(decode::<StoredWebhookDelivery>(row?.1.value())?);
            }
            deliveries
        };
        for delivery in deliveries {
            let mut table = tx.open_table(WEBHOOK_DELIVERIES_BY_JOB)?;
            let key = job_child_key(&delivery.job_id, delivery.id);
            table.insert(key.as_str(), delivery.id)?;
        }

        let attempts = {
            let table = tx.open_table(ATTEMPTS)?;
            let mut attempts = Vec::new();
            for row in table.iter()? {
                attempts.push(decode::<AttemptRecord>(row?.1.value())?);
            }
            attempts
        };
        for attempt in attempts {
            let mut table = tx.open_table(ATTEMPTS_BY_JOB)?;
            let key = job_child_key(&attempt.job_id, attempt.id);
            table.insert(key.as_str(), attempt.id)?;
        }

        Ok(())
    }

    fn get_job_in_tx(tx: &redb::ReadTransaction, id: &str) -> Result<Job> {
        let table = tx.open_table(JOBS)?;
        match table.get(id)? {
            Some(value) => decode(value.value()),
            None => Err(anyhow!("job not found: {id}")),
        }
    }

    fn get_job_in_write_tx(tx: &redb::WriteTransaction, id: &str) -> Result<Job> {
        let table = tx.open_table(JOBS)?;
        match table.get(id)? {
            Some(value) => decode(value.value()),
            None => Err(anyhow!("job not found: {id}")),
        }
    }

    fn insert_event(
        tx: &redb::WriteTransaction,
        job_id: &str,
        status: JobStatus,
        message: &str,
        details_json: Option<&str>,
        timestamp: &str,
    ) -> Result<()> {
        let id = next_sequence(tx, "events")?;
        let event = JobEvent {
            id: id as i64,
            job_id: job_id.to_string(),
            status,
            message: message.to_string(),
            details_json: details_json.map(ToOwned::to_owned),
            created_at: parse_stored_time(timestamp)?,
        };
        let bytes = encode(&event)?;
        {
            let mut table = tx.open_table(EVENTS)?;
            table.insert(id, bytes.as_slice())?;
        }
        {
            let mut table = tx.open_table(EVENTS_BY_JOB)?;
            let key = job_child_key(job_id, id);
            table.insert(key.as_str(), id)?;
        }
        Ok(())
    }

    fn set_status_in_write_tx(
        tx: &redb::WriteTransaction,
        job_id: &str,
        status: JobStatus,
        message: &str,
        details_json: Option<&str>,
        last_error: Option<&str>,
    ) -> Result<Job> {
        let timestamp = format_time(now());
        let mut job = Self::get_job_in_write_tx(tx, job_id)?;
        Self::remove_job_indexes(tx, &job)?;
        job.status = status;
        job.updated_at = parse_stored_time(&timestamp)?;
        if status == JobStatus::Queued && job.queued_at.is_none() {
            job.queued_at = Some(parse_stored_time(&timestamp)?);
        }
        if matches!(
            status,
            JobStatus::Processing | JobStatus::Dispatching | JobStatus::Printing
        ) && job.started_at.is_none()
        {
            job.started_at = Some(parse_stored_time(&timestamp)?);
        }
        if status == JobStatus::Completed && job.completed_at.is_none() {
            job.completed_at = Some(parse_stored_time(&timestamp)?);
        }
        if status == JobStatus::Canceled && job.canceled_at.is_none() {
            job.canceled_at = Some(parse_stored_time(&timestamp)?);
        }
        job.last_error = last_error.map(ToOwned::to_owned);
        Self::put_job(tx, &job)?;
        Self::insert_job_indexes(tx, &job)?;
        Self::insert_event(tx, job_id, status, message, details_json, &timestamp)?;
        Ok(job)
    }

    fn finish_attempt_in_write_tx(
        tx: &redb::WriteTransaction,
        job_id: &str,
        status: JobStatus,
        error: Option<&str>,
    ) -> Result<()> {
        let prefix = job_child_prefix(job_id);
        let end = prefix_end(&prefix);
        let mut last_id = None;
        {
            let table = tx.open_table(ATTEMPTS_BY_JOB)?;
            for row in table.range(prefix.as_str()..end.as_str())? {
                last_id = Some(row?.1.value());
            }
        }
        let Some(id) = last_id else {
            return Ok(());
        };
        let mut attempt = {
            let table = tx.open_table(ATTEMPTS)?;
            let Some(value) = table.get(id)? else {
                return Ok(());
            };
            decode::<AttemptRecord>(value.value())?
        };
        attempt.status = status;
        attempt.finished_at = Some(format_time(now()));
        attempt.error = error.map(ToOwned::to_owned);
        let bytes = encode(&attempt)?;
        let mut table = tx.open_table(ATTEMPTS)?;
        table.insert(id, bytes.as_slice())?;
        Ok(())
    }

    fn recover_stale_jobs_before(&self, cutoff: chrono::DateTime<Utc>) -> Result<StaleRecovery> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let start = "inflight\0".to_string();
        let end = format!("inflight\0{}\0{}", format_time(cutoff), high_suffix());
        let mut candidates = Vec::new();
        {
            let table = tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED)?;
            for row in table.range(start.as_str()..end.as_str())? {
                let row = row?;
                candidates.push((row.0.value().to_string(), row.1.value().to_string()));
            }
        }

        let mut recovery = StaleRecovery::default();
        for (index_key, id) in &candidates {
            let job = match Self::get_job_in_write_tx(&tx, id) {
                Ok(job) => job,
                Err(_) => {
                    remove_str_key(&tx, JOBS_BY_IN_FLIGHT_UPDATED, index_key)?;
                    continue;
                }
            };
            if !is_in_flight_status(job.status) {
                remove_str_key(&tx, JOBS_BY_IN_FLIGHT_UPDATED, index_key)?;
                continue;
            }

            let current_index_key = job_in_flight_updated_key(&job);
            if current_index_key != *index_key {
                remove_str_key(&tx, JOBS_BY_IN_FLIGHT_UPDATED, index_key)?;
                let mut table = tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED)?;
                table.insert(current_index_key.as_str(), job.id.as_str())?;
            }
            if job.updated_at >= cutoff {
                continue;
            }

            if job.status == JobStatus::Printing {
                let updated = Self::set_status_in_write_tx(
                    &tx,
                    id,
                    JobStatus::NeedsAttention,
                    "print command exceeded processing timeout; manual review required before retry",
                    None,
                    Some("print command may still be active"),
                )?;
                recovery.needs_attention.push(updated);
            } else {
                Self::set_status_in_write_tx(
                    &tx,
                    id,
                    JobStatus::Queued,
                    "job recovered after service restart or timeout",
                    None,
                    Some("recovered stale in-flight job"),
                )?;
            }
            recovery.recovered += 1;
        }
        tx.commit()?;
        Ok(recovery)
    }
}

impl DbBackend for RedbBackend {
    fn seed_printers(&self, printers: &[PrinterConfig]) -> Result<()> {
        for printer in printers {
            if !printer.name.trim().is_empty() {
                self.upsert_printer(
                    printer.name.trim(),
                    &printer.driver,
                    printer.uri.as_deref(),
                    printer.enabled,
                )?;
            }
        }
        Ok(())
    }

    fn upsert_printer(
        &self,
        name: &str,
        driver: &str,
        uri: Option<&str>,
        enabled: bool,
    ) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Ok(());
        }
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let timestamp = format_time(now());
        let created_at = {
            let table = tx.open_table(PRINTERS)?;
            table
                .get(name)?
                .map(|value| decode::<Printer>(value.value()))
                .transpose()?
                .map(|printer| printer.created_at)
                .unwrap_or(parse_stored_time(&timestamp)?)
        };
        let printer = Printer {
            name: name.to_string(),
            driver: driver.to_string(),
            uri: uri.map(ToOwned::to_owned),
            enabled,
            created_at,
            updated_at: parse_stored_time(&timestamp)?,
        };
        let bytes = encode(&printer)?;
        {
            let mut table = tx.open_table(PRINTERS)?;
            table.insert(name, bytes.as_slice())?;
        }
        tx.commit()?;
        Ok(())
    }

    fn require_enabled_printer(&self, name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("printer is required"));
        }
        let tx = self.db.begin_read()?;
        let table = tx.open_table(PRINTERS)?;
        let exists = table
            .get(trimmed)?
            .map(|value| decode::<Printer>(value.value()))
            .transpose()?
            .map(|printer| printer.enabled)
            .unwrap_or(false);
        if exists {
            Ok(())
        } else {
            Err(anyhow!("unknown or disabled printer: {trimmed}"))
        }
    }

    fn create_job(&self, record: CreateJobRecord) -> Result<Job> {
        self.require_enabled_printer(&record.printer)?;
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        {
            let table = tx.open_table(JOBS)?;
            if table.get(record.id.as_str())?.is_some() {
                return Err(anyhow!("job already exists: {}", record.id));
            }
        }
        if let Some(key) = record.idempotency_key.as_deref() {
            let table = tx.open_table(IDEMPOTENCY_KEYS)?;
            if table.get(key)?.is_some() {
                return Err(anyhow!("idempotency key already exists: {key}"));
            }
        }
        let timestamp = format_time(now());
        let job = Job {
            id: record.id.clone(),
            name: record.name,
            printer: record.printer,
            status: JobStatus::Queued,
            original_filename: record.original_filename,
            file_path: record.file_path,
            metadata_path: record.metadata_path,
            content_type: record.content_type,
            size_bytes: record.size_bytes,
            idempotency_key: record.idempotency_key,
            webhook_url: record.webhook_url,
            attempts: 0,
            max_attempts: record.max_attempts,
            last_error: None,
            created_at: parse_stored_time(&timestamp)?,
            updated_at: parse_stored_time(&timestamp)?,
            queued_at: Some(parse_stored_time(&timestamp)?),
            started_at: None,
            completed_at: None,
            canceled_at: None,
            storage_mode: "internal".to_string(),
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
        Self::put_job(&tx, &job)?;
        Self::insert_job_indexes(&tx, &job)?;
        Self::insert_event(
            &tx,
            &record.id,
            JobStatus::Received,
            "job received",
            None,
            &timestamp,
        )?;
        Self::insert_event(
            &tx,
            &record.id,
            JobStatus::Stored,
            "file stored",
            None,
            &timestamp,
        )?;
        Self::insert_event(
            &tx,
            &record.id,
            JobStatus::Queued,
            "job queued",
            None,
            &timestamp,
        )?;
        tx.commit()?;
        Ok(job)
    }

    fn create_completed_capture_job(&self, record: CreateCaptureJobRecord) -> Result<Job> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        {
            let table = tx.open_table(JOBS)?;
            if table.get(record.id.as_str())?.is_some() {
                return Err(anyhow!("job already exists: {}", record.id));
            }
        }
        let timestamp = format_time(now());
        let job = Job {
            id: record.id.clone(),
            name: record.name,
            printer: record.printer,
            status: JobStatus::Completed,
            original_filename: Some(record.output_filename.clone()),
            file_path: record.output_path.clone(),
            metadata_path: String::new(),
            content_type: Some("application/pdf".to_string()),
            size_bytes: record.size_bytes,
            idempotency_key: None,
            webhook_url: record.webhook_url,
            attempts: 0,
            max_attempts: 0,
            last_error: None,
            created_at: parse_stored_time(&timestamp)?,
            updated_at: parse_stored_time(&timestamp)?,
            queued_at: None,
            started_at: None,
            completed_at: Some(parse_stored_time(&timestamp)?),
            canceled_at: None,
            storage_mode: "capture_pdf_dir".to_string(),
            output_path: Some(record.output_path),
            output_filename: Some(record.output_filename),
            output_sha256: Some(record.output_sha256),
            previous_output_exists: Some(record.previous_output_exists),
            previous_output_size_bytes: record.previous_output_size_bytes,
            previous_output_sha256: record.previous_output_sha256,
            previous_output_modified_at: record.previous_output_modified_at,
            source_job_name: record.source_job_name,
            source_document_name: record.source_document_name,
        };
        Self::put_job(&tx, &job)?;
        Self::insert_job_indexes(&tx, &job)?;
        Self::insert_event(
            &tx,
            &record.id,
            JobStatus::Received,
            "capture job received",
            None,
            &timestamp,
        )?;
        Self::insert_event(
            &tx,
            &record.id,
            JobStatus::Completed,
            "capture PDF written to business directory",
            None,
            &timestamp,
        )?;
        tx.commit()?;
        Ok(job)
    }

    fn find_job_by_idempotency_key(&self, key: &str) -> Result<Option<Job>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(IDEMPOTENCY_KEYS)?;
        let Some(job_id) = table.get(key)? else {
            return Ok(None);
        };
        Self::get_job_in_tx(&tx, job_id.value()).map(Some)
    }

    fn get_job(&self, id: &str) -> Result<Job> {
        let tx = self.db.begin_read()?;
        Self::get_job_in_tx(&tx, id)
    }

    fn list_jobs(&self, status: Option<JobStatus>, limit: usize) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 500);
        let tx = self.db.begin_read()?;
        let mut ids = Vec::new();
        if let Some(status) = status {
            let prefix = format!("{}\0", status.as_str());
            let end = prefix_end(&prefix);
            let table = tx.open_table(JOBS_BY_STATUS_CREATED)?;
            for row in table.range(prefix.as_str()..end.as_str())?.rev() {
                ids.push(row?.1.value().to_string());
                if ids.len() >= limit {
                    break;
                }
            }
        } else {
            let table = tx.open_table(JOBS_BY_CREATED)?;
            for row in table.iter()?.rev() {
                ids.push(row?.1.value().to_string());
                if ids.len() >= limit {
                    break;
                }
            }
        }
        let mut jobs = Vec::new();
        for id in ids {
            match Self::get_job_in_tx(&tx, &id) {
                Ok(job) => jobs.push(job),
                Err(err) => {
                    tracing::warn!(job_id = %id, error = %err, "skipping unreadable job row in list_jobs")
                }
            }
        }
        Ok(jobs)
    }

    fn list_events(&self, job_id: &str) -> Result<Vec<JobEvent>> {
        let tx = self.db.begin_read()?;
        let prefix = job_child_prefix(job_id);
        let end = prefix_end(&prefix);
        let ids = {
            let table = tx.open_table(EVENTS_BY_JOB)?;
            let mut ids = Vec::new();
            for row in table.range(prefix.as_str()..end.as_str())? {
                ids.push(row?.1.value());
            }
            ids
        };
        let table = tx.open_table(EVENTS)?;
        let mut events = Vec::new();
        for id in ids {
            if let Some(value) = table.get(id)? {
                events.push(decode(value.value())?);
            }
        }
        Ok(events)
    }

    #[cfg(test)]
    fn insert_log(&self, record: CreateLogRecord) -> Result<LogRecord> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let id = next_sequence(&tx, "logs")?;
        let created_at = record.created_at.unwrap_or_else(now);
        let log = LogRecord {
            id: id as i64,
            source: normalize_log_source(&record.source),
            level: record.level,
            target: record.target,
            message: record.message,
            fields_json: record.fields_json,
            text: record.text,
            job_id: record.job_id,
            connection_id: record.connection_id,
            created_at,
        };
        Self::put_log(&tx, &log)?;
        Self::insert_log_indexes(&tx, &log)?;
        tx.commit()?;
        Ok(log)
    }

    fn list_logs_page(
        &self,
        source: &str,
        offset: usize,
        limit: usize,
        query: Option<&str>,
    ) -> Result<LogPage> {
        let limit = limit.clamp(1, 5_000);
        self.list_logs_window(source, offset, Some(limit), query)
    }

    #[cfg(test)]
    fn prune_logs(
        &self,
        cutoff: chrono::DateTime<Utc>,
        max_records: usize,
        limit: usize,
    ) -> Result<usize> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let max_records = max_records.max(1);
        let limit = limit.clamp(1, 10_000);
        let mut removals = Vec::<(u64, String)>::new();
        let mut seen = HashSet::<u64>::new();

        collect_stale_log_removals(&tx, cutoff, limit, &mut removals, &mut seen)?;

        if removals.len() < limit {
            let total = {
                let table = tx.open_table(LOGS)?;
                let mut count = 0_usize;
                for row in table.iter()? {
                    row?;
                    count += 1;
                }
                count
            };
            let overflow = total.saturating_sub(max_records);
            if overflow > 0 {
                collect_oldest_log_removals(
                    &tx,
                    overflow,
                    limit - removals.len(),
                    &mut removals,
                    &mut seen,
                )?;
            }
        }

        if removals.is_empty() {
            return Ok(0);
        }

        {
            let mut table = tx.open_table(LOGS)?;
            for (id, _) in &removals {
                table.remove(*id)?;
            }
        }
        {
            let mut table = tx.open_table(LOGS_BY_SOURCE_CREATED)?;
            for (_, key) in &removals {
                table.remove(key.as_str())?;
            }
        }
        let removed = removals.len();
        tx.commit()?;
        Ok(removed)
    }

    fn list_printers(&self) -> Result<Vec<Printer>> {
        let tx = self.db.begin_read()?;
        let table = tx.open_table(PRINTERS)?;
        let mut printers = Vec::new();
        for row in table.iter()? {
            printers.push(decode::<Printer>(row?.1.value())?);
        }
        printers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(printers)
    }

    fn terminal_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 1_000);
        let tx = self.db.begin_read()?;
        let start = "terminal\0".to_string();
        let end = format!("terminal\0{}\0", format_time(cutoff));
        let mut candidates = Vec::new();
        let table = tx.open_table(JOBS_BY_TERMINAL_UPDATED)?;
        for row in table.range(start.as_str()..end.as_str())? {
            let row = row?;
            candidates.push((row.0.value().to_string(), row.1.value().to_string()));
            if candidates.len() >= limit {
                break;
            }
        }
        drop(table);
        let mut jobs = Vec::new();
        for (index_key, id) in candidates {
            let job = Self::get_job_in_tx(&tx, &id)?;
            if !job.status.is_terminal()
                || job_terminal_updated_key(&job) != index_key
                || job.updated_at >= cutoff
            {
                continue;
            }
            jobs.push(job);
        }
        Ok(jobs)
    }

    fn needs_attention_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 1_000);
        let tx = self.db.begin_read()?;
        let prefix = format!("{}\0", JobStatus::NeedsAttention.as_str());
        let end = prefix_end(&prefix);
        let table = tx.open_table(JOBS_BY_STATUS_CREATED)?;
        let mut ids = Vec::new();
        for row in table.range(prefix.as_str()..end.as_str())? {
            ids.push(row?.1.value().to_string());
        }
        drop(table);
        let mut jobs = Vec::new();
        for id in ids {
            let job = Self::get_job_in_tx(&tx, &id)?;
            if job.status == JobStatus::NeedsAttention && job.updated_at < cutoff {
                jobs.push(job);
                if jobs.len() >= limit {
                    break;
                }
            }
        }
        Ok(jobs)
    }

    fn delete_job(&self, job_id: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let job = {
            let table = tx.open_table(JOBS)?;
            table
                .get(job_id)?
                .map(|value| decode::<Job>(value.value()))
                .transpose()?
        };
        if let Some(job) = job {
            Self::remove_job_indexes(&tx, &job)?;
        }
        {
            let mut table = tx.open_table(JOBS)?;
            table.remove(job_id)?;
        }
        remove_child_records(&tx, EVENTS_BY_JOB, EVENTS, job_id)?;
        remove_child_records(&tx, ATTEMPTS_BY_JOB, ATTEMPTS, job_id)?;
        remove_child_records(&tx, WEBHOOK_DELIVERIES_BY_JOB, WEBHOOK_DELIVERIES, job_id)?;
        remove_webhooks_for_job(&tx, job_id)?;
        tx.commit()?;
        Ok(())
    }

    fn cancel_job(&self, job_id: &str) -> Result<Job> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let job = Self::get_job_in_write_tx(&tx, job_id)?;
        if job.status.is_terminal() {
            tx.commit()?;
            return Ok(job);
        }
        let job = Self::set_status_in_write_tx(
            &tx,
            job_id,
            JobStatus::Canceled,
            "job canceled",
            None,
            None,
        )?;
        tx.commit()?;
        Ok(job)
    }

    fn retry_job(&self, job_id: &str) -> Result<Job> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let mut job = Self::get_job_in_write_tx(&tx, job_id)?;
        if !matches!(
            job.status,
            JobStatus::Failed | JobStatus::Canceled | JobStatus::NeedsAttention
        ) {
            return Err(anyhow!(
                "job {job_id} cannot be retried from {}",
                job.status
            ));
        }
        let timestamp = format_time(now());
        Self::remove_job_indexes(&tx, &job)?;
        job.status = JobStatus::Queued;
        job.attempts = 0;
        job.last_error = None;
        job.queued_at = Some(parse_stored_time(&timestamp)?);
        job.started_at = None;
        job.completed_at = None;
        job.canceled_at = None;
        job.updated_at = parse_stored_time(&timestamp)?;
        Self::put_job(&tx, &job)?;
        Self::insert_job_indexes(&tx, &job)?;
        Self::insert_event(
            &tx,
            job_id,
            JobStatus::Queued,
            "job queued for retry",
            None,
            &timestamp,
        )?;
        tx.commit()?;
        Ok(job)
    }

    fn recover_stale_jobs(&self, processing_timeout_secs: i64) -> Result<StaleRecovery> {
        let cutoff = Utc::now() - ChronoDuration::seconds(processing_timeout_secs.max(1));
        self.recover_stale_jobs_before(cutoff)
    }

    fn queued_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 500);
        let tx = self.db.begin_read()?;
        let table = tx.open_table(JOBS_BY_QUEUE)?;
        let mut ids = Vec::new();
        for row in table.iter()? {
            ids.push(row?.1.value().to_string());
            if ids.len() >= limit {
                break;
            }
        }
        drop(table);
        let mut jobs = Vec::new();
        for id in ids {
            jobs.push(Self::get_job_in_tx(&tx, &id)?);
        }
        Ok(jobs)
    }

    fn claim_job(&self, job_id: &str) -> Result<Option<Job>> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let mut job = match Self::get_job_in_write_tx(&tx, job_id) {
            Ok(job) if job.status == JobStatus::Queued => job,
            Ok(_) | Err(_) => return Ok(None),
        };
        let timestamp = format_time(now());
        Self::remove_job_indexes(&tx, &job)?;
        job.status = JobStatus::Processing;
        job.attempts += 1;
        job.updated_at = parse_stored_time(&timestamp)?;
        job.started_at = Some(parse_stored_time(&timestamp)?);
        job.last_error = None;
        Self::put_job(&tx, &job)?;
        Self::insert_job_indexes(&tx, &job)?;
        Self::insert_event(
            &tx,
            job_id,
            JobStatus::Processing,
            "worker claimed job",
            None,
            &timestamp,
        )?;
        let attempt_id = next_sequence(&tx, "attempts")?;
        let attempt = AttemptRecord {
            id: attempt_id,
            job_id: job_id.to_string(),
            attempt_no: job.attempts,
            status: JobStatus::Processing,
            started_at: timestamp,
            finished_at: None,
            error: None,
        };
        let bytes = encode(&attempt)?;
        {
            let mut table = tx.open_table(ATTEMPTS)?;
            table.insert(attempt_id, bytes.as_slice())?;
        }
        {
            let mut table = tx.open_table(ATTEMPTS_BY_JOB)?;
            let key = job_child_key(job_id, attempt_id);
            table.insert(key.as_str(), attempt_id)?;
        }
        tx.commit()?;
        Ok(Some(job))
    }

    fn complete_job(&self, job: &Job) -> Result<Option<Job>> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let current = Self::get_job_in_write_tx(&tx, job.id.as_str())?;
        if current.status.is_terminal()
            || current.status == JobStatus::Canceled
            || current.attempts != job.attempts
        {
            return Ok(None);
        }
        Self::finish_attempt_in_write_tx(&tx, job.id.as_str(), JobStatus::Completed, None)?;
        let job = Self::set_status_in_write_tx(
            &tx,
            &job.id,
            JobStatus::Completed,
            "job completed",
            None,
            None,
        )?;
        tx.commit()?;
        Ok(Some(job))
    }

    fn cancel_current_attempt(&self, job_id: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        Self::finish_attempt_in_write_tx(
            &tx,
            job_id,
            JobStatus::Canceled,
            Some("job canceled while processing"),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn fail_or_retry_job(&self, job: &Job, error: &str) -> Result<Option<Job>> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let current = Self::get_job_in_write_tx(&tx, job.id.as_str())?;
        if current.status != JobStatus::Printing || current.attempts != job.attempts {
            return Ok(None);
        }
        Self::finish_attempt_in_write_tx(&tx, job.id.as_str(), JobStatus::Failed, Some(error))?;
        let details = serde_json::json!({
            "attempt": current.attempts,
            "max_attempts": current.max_attempts
        })
        .to_string();
        let updated = if current.attempts < current.max_attempts {
            Self::set_status_in_write_tx(
                &tx,
                &current.id,
                JobStatus::Queued,
                "print attempt failed; job queued for retry",
                Some(&details),
                Some(error),
            )?
        } else {
            Self::set_status_in_write_tx(
                &tx,
                &current.id,
                JobStatus::Failed,
                "job failed",
                Some(&details),
                Some(error),
            )?
        };
        tx.commit()?;
        Ok(Some(updated))
    }

    fn mark_dispatching(&self, job_id: &str) -> Result<Option<Job>> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let current = Self::get_job_in_write_tx(&tx, job_id)?;
        if current.status != JobStatus::Processing {
            return Ok(None);
        }
        let job = Self::set_status_in_write_tx(
            &tx,
            job_id,
            JobStatus::Dispatching,
            "dispatching to print adapter",
            None,
            None,
        )?;
        tx.commit()?;
        Ok(Some(job))
    }

    fn mark_printing(&self, job_id: &str) -> Result<Option<Job>> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let current = Self::get_job_in_write_tx(&tx, job_id)?;
        if current.status != JobStatus::Dispatching {
            return Ok(None);
        }
        let job = Self::set_status_in_write_tx(
            &tx,
            job_id,
            JobStatus::Printing,
            "print command started",
            None,
            None,
        )?;
        tx.commit()?;
        Ok(Some(job))
    }

    fn record_webhook_delivery(&self, delivery: WebhookDeliveryRecord) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let id = next_sequence(&tx, "webhook_deliveries")?;
        let stored = StoredWebhookDelivery {
            id,
            job_id: delivery.job_id,
            event: delivery.event,
            url: delivery.url,
            attempt: delivery.attempt,
            status_code: delivery.status_code,
            response_body: delivery.response_body,
            error: delivery.error,
            created_at: format_time(now()),
        };
        let bytes = encode(&stored)?;
        {
            let mut table = tx.open_table(WEBHOOK_DELIVERIES)?;
            table.insert(id, bytes.as_slice())?;
        }
        {
            let mut table = tx.open_table(WEBHOOK_DELIVERIES_BY_JOB)?;
            let key = job_child_key(&stored.job_id, id);
            table.insert(key.as_str(), id)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn enqueue_webhook_outbox(
        &self,
        job_id: &str,
        event: &str,
        url: &str,
        allow_internal_hosts: bool,
        payload_json: &str,
        max_attempts: i64,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let id = next_sequence(&tx, "webhook_outbox")?;
        let timestamp = format_time(now());
        let item = WebhookOutboxRecord {
            id,
            job_id: job_id.to_string(),
            event: event.to_string(),
            url: url.to_string(),
            allow_internal_hosts,
            payload_json: payload_json.to_string(),
            status: "pending".to_string(),
            attempts: 0,
            max_attempts: max_attempts.max(1),
            next_attempt_at: timestamp.clone(),
            last_error: None,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            delivered_at: None,
        };
        put_webhook_outbox(&tx, &item)?;
        insert_webhook_outbox_by_job(&tx, &item)?;
        insert_webhook_due(&tx, &item)?;
        tx.commit()?;
        Ok(())
    }

    fn due_webhook_outbox(&self, limit: usize) -> Result<Vec<WebhookOutboxItem>> {
        let limit = limit.clamp(1, 500);
        let tx = self.db.begin_read()?;
        let start = "due\0".to_string();
        let end = format!("due\0{}\0{}", format_time(now()), high_suffix());
        let table = tx.open_table(WEBHOOK_DUE)?;
        let mut ids = Vec::new();
        for row in table.range(start.as_str()..end.as_str())? {
            ids.push(row?.1.value());
            if ids.len() >= limit {
                break;
            }
        }
        drop(table);
        let table = tx.open_table(WEBHOOK_OUTBOX)?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(value) = table.get(id)? {
                let item = decode::<WebhookOutboxRecord>(value.value())?;
                if item.status == "pending" {
                    out.push(item.into_outbox_item()?);
                }
            }
        }
        Ok(out)
    }

    fn mark_webhook_outbox_delivered(&self, id: i64) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let mut item = get_webhook_outbox(&tx, id as u64)?;
        remove_webhook_due(&tx, &item)?;
        let timestamp = format_time(now());
        item.status = "delivered".to_string();
        item.updated_at = timestamp.clone();
        item.delivered_at = Some(timestamp);
        item.last_error = None;
        put_webhook_outbox(&tx, &item)?;
        tx.commit()?;
        Ok(())
    }

    fn mark_webhook_outbox_retry(
        &self,
        id: i64,
        attempts: i64,
        next_attempt_at: chrono::DateTime<Utc>,
        error: &str,
    ) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let mut item = get_webhook_outbox(&tx, id as u64)?;
        remove_webhook_due(&tx, &item)?;
        item.attempts = attempts;
        item.next_attempt_at = format_time(next_attempt_at);
        item.last_error = Some(error.to_string());
        item.updated_at = format_time(now());
        put_webhook_outbox(&tx, &item)?;
        insert_webhook_due(&tx, &item)?;
        tx.commit()?;
        Ok(())
    }

    fn mark_webhook_outbox_failed(&self, id: i64, attempts: i64, error: &str) -> Result<()> {
        let _guard = self.write_guard()?;
        let tx = self.db.begin_write()?;
        let mut item = get_webhook_outbox(&tx, id as u64)?;
        remove_webhook_due(&tx, &item)?;
        item.status = "failed".to_string();
        item.attempts = attempts;
        item.last_error = Some(error.to_string());
        item.updated_at = format_time(now());
        put_webhook_outbox(&tx, &item)?;
        tx.commit()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AttemptRecord {
    id: u64,
    job_id: String,
    attempt_no: i64,
    status: JobStatus,
    started_at: String,
    finished_at: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredWebhookDelivery {
    id: u64,
    job_id: String,
    event: String,
    url: String,
    attempt: i64,
    status_code: Option<i64>,
    response_body: Option<String>,
    error: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WebhookOutboxRecord {
    id: u64,
    job_id: String,
    event: String,
    url: String,
    #[serde(default)]
    allow_internal_hosts: bool,
    payload_json: String,
    status: String,
    attempts: i64,
    max_attempts: i64,
    next_attempt_at: String,
    last_error: Option<String>,
    created_at: String,
    updated_at: String,
    delivered_at: Option<String>,
}

impl WebhookOutboxRecord {
    fn into_outbox_item(self) -> Result<WebhookOutboxItem> {
        Ok(WebhookOutboxItem {
            id: self.id as i64,
            job_id: self.job_id,
            event: self.event,
            url: self.url,
            allow_internal_hosts: self.allow_internal_hosts,
            payload_json: self.payload_json,
            attempts: self.attempts,
            max_attempts: self.max_attempts,
            next_attempt_at: parse_stored_time(&self.next_attempt_at)?,
        })
    }
}

fn database_registry_key(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let Some(parent) = path.parent() else {
        return Ok(path);
    };
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create database dir {}", parent.display()))?;
    let parent = fs::canonicalize(parent)
        .with_context(|| format!("failed to canonicalize database dir {}", parent.display()))?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("database path has no file name: {}", path.display()))?;
    Ok(parent.join(file_name))
}

fn next_sequence(tx: &redb::WriteTransaction, name: &str) -> Result<u64> {
    let mut table = tx.open_table(SEQUENCES)?;
    let next = table.get(name)?.map(|value| value.value() + 1).unwrap_or(1);
    table.insert(name, next)?;
    Ok(next)
}

fn clear_str_key_table<V>(
    tx: &redb::WriteTransaction,
    table: TableDefinition<&str, V>,
) -> Result<()>
where
    V: redb::Value + 'static,
{
    let keys = {
        let table = tx.open_table(table)?;
        let mut keys = Vec::new();
        for row in table.iter()? {
            keys.push(row?.0.value().to_string());
        }
        keys
    };
    let mut table = tx.open_table(table)?;
    for key in keys {
        table.remove(key.as_str())?;
    }
    Ok(())
}

fn remove_str_key<V>(
    tx: &redb::WriteTransaction,
    table: TableDefinition<&str, V>,
    key: &str,
) -> Result<()>
where
    V: redb::Value + 'static,
{
    let mut table = tx.open_table(table)?;
    table.remove(key)?;
    Ok(())
}

fn put_webhook_outbox(tx: &redb::WriteTransaction, item: &WebhookOutboxRecord) -> Result<()> {
    let bytes = encode(item)?;
    let mut table = tx.open_table(WEBHOOK_OUTBOX)?;
    table.insert(item.id, bytes.as_slice())?;
    Ok(())
}

fn insert_webhook_outbox_by_job(
    tx: &redb::WriteTransaction,
    item: &WebhookOutboxRecord,
) -> Result<()> {
    let mut table = tx.open_table(WEBHOOK_OUTBOX_BY_JOB)?;
    let key = job_child_key(&item.job_id, item.id);
    table.insert(key.as_str(), item.id)?;
    Ok(())
}

fn get_webhook_outbox(tx: &redb::WriteTransaction, id: u64) -> Result<WebhookOutboxRecord> {
    let table = tx.open_table(WEBHOOK_OUTBOX)?;
    let Some(value) = table.get(id)? else {
        return Err(anyhow!("webhook outbox item not found: {id}"));
    };
    decode(value.value())
}

fn insert_webhook_due(tx: &redb::WriteTransaction, item: &WebhookOutboxRecord) -> Result<()> {
    if item.status != "pending" {
        return Ok(());
    }
    let mut table = tx.open_table(WEBHOOK_DUE)?;
    let key = webhook_due_key(item);
    table.insert(key.as_str(), item.id)?;
    Ok(())
}

fn remove_webhook_due(tx: &redb::WriteTransaction, item: &WebhookOutboxRecord) -> Result<()> {
    let mut table = tx.open_table(WEBHOOK_DUE)?;
    let key = webhook_due_key(item);
    table.remove(key.as_str())?;
    Ok(())
}

fn remove_webhooks_for_job(tx: &redb::WriteTransaction, job_id: &str) -> Result<()> {
    let entries = {
        let prefix = job_child_prefix(job_id);
        let end = prefix_end(&prefix);
        let table = tx.open_table(WEBHOOK_OUTBOX_BY_JOB)?;
        let mut entries = Vec::new();
        for row in table.range(prefix.as_str()..end.as_str())? {
            let row = row?;
            entries.push((row.0.value().to_string(), row.1.value()));
        }
        entries
    };
    for (key, id) in entries {
        if let Some(item) = {
            let table = tx.open_table(WEBHOOK_OUTBOX)?;
            table
                .get(id)?
                .map(|value| decode::<WebhookOutboxRecord>(value.value()))
                .transpose()?
        } {
            remove_webhook_due(tx, &item)?;
            let mut table = tx.open_table(WEBHOOK_OUTBOX)?;
            table.remove(id)?;
        }
        let mut table = tx.open_table(WEBHOOK_OUTBOX_BY_JOB)?;
        table.remove(key.as_str())?;
    }
    Ok(())
}

fn remove_child_records(
    tx: &redb::WriteTransaction,
    by_parent: TableDefinition<&str, u64>,
    records: TableDefinition<u64, &[u8]>,
    parent_id: &str,
) -> Result<()> {
    let prefix = job_child_prefix(parent_id);
    let end = prefix_end(&prefix);
    let mut entries = Vec::new();
    {
        let table = tx.open_table(by_parent)?;
        for row in table.range(prefix.as_str()..end.as_str())? {
            let row = row?;
            entries.push((row.0.value().to_string(), row.1.value()));
        }
    }
    for (key, id) in entries {
        {
            let mut table = tx.open_table(by_parent)?;
            table.remove(key.as_str())?;
        }
        {
            let mut table = tx.open_table(records)?;
            table.remove(id)?;
        }
    }
    Ok(())
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).context("failed to encode database value")
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("failed to decode database value")
}

fn parse_stored_time(value: &str) -> Result<chrono::DateTime<Utc>> {
    Ok(chrono::DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
}

fn job_created_key(job: &Job) -> String {
    format!("{}\0{}", format_time(job.created_at), job.id)
}

fn job_status_created_key(job: &Job) -> String {
    format!(
        "{}\0{}\0{}",
        job.status.as_str(),
        format_time(job.created_at),
        job.id
    )
}

fn job_queue_key(job: &Job) -> String {
    let queued_at = job.queued_at.unwrap_or(job.created_at);
    format!(
        "{}\0{}\0{}",
        format_time(queued_at),
        format_time(job.created_at),
        job.id
    )
}

fn job_terminal_updated_key(job: &Job) -> String {
    format!("terminal\0{}\0{}", format_time(job.updated_at), job.id)
}

fn log_source_created_key(log: &LogRecord) -> String {
    format!(
        "{}\0{}\0{:020}",
        normalize_log_source(&log.source),
        format_time(log.created_at),
        log.id
    )
}

#[cfg(test)]
fn collect_stale_log_removals(
    tx: &redb::WriteTransaction,
    cutoff: chrono::DateTime<Utc>,
    limit: usize,
    removals: &mut Vec<(u64, String)>,
    seen: &mut HashSet<u64>,
) -> Result<()> {
    let start_len = removals.len();
    for source in ["daemon", "filter", "diagnostics"] {
        if removals.len() - start_len >= limit {
            break;
        }
        let prefix = format!("{source}\0");
        let end = format!("{source}\0{}\0", format_time(cutoff));
        let table = tx.open_table(LOGS_BY_SOURCE_CREATED)?;
        for row in table.range(prefix.as_str()..end.as_str())? {
            let row = row?;
            let id = row.1.value();
            if seen.insert(id) {
                removals.push((id, row.0.value().to_string()));
                if removals.len() - start_len >= limit {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn collect_oldest_log_removals(
    tx: &redb::WriteTransaction,
    overflow: usize,
    limit: usize,
    removals: &mut Vec<(u64, String)>,
    seen: &mut HashSet<u64>,
) -> Result<()> {
    let table = tx.open_table(LOGS)?;
    let mut oldest_seen = 0_usize;
    let start_len = removals.len();
    for row in table.iter()? {
        let row = row?;
        let id = row.0.value();
        if oldest_seen >= overflow {
            break;
        }
        oldest_seen += 1;
        if !seen.insert(id) {
            continue;
        }
        let log = decode::<LogRecord>(row.1.value())?;
        removals.push((id, log_source_created_key(&log)));
        if removals.len() - start_len >= limit {
            break;
        }
    }
    Ok(())
}

fn normalize_log_source(source: &str) -> String {
    match source.trim().to_ascii_lowercase().as_str() {
        "filter" => "filter".to_string(),
        "diagnostics" => "diagnostics".to_string(),
        _ => "daemon".to_string(),
    }
}

fn log_matches(log: &LogRecord, needle: &str) -> bool {
    contains_ascii_case_insensitive(&log.text, needle)
        || contains_ascii_case_insensitive(&log.message, needle)
        || contains_ascii_case_insensitive(log.fields_json.as_deref().unwrap_or_default(), needle)
        || contains_ascii_case_insensitive(log.job_id.as_deref().unwrap_or_default(), needle)
        || contains_ascii_case_insensitive(log.connection_id.as_deref().unwrap_or_default(), needle)
}

fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let needle = needle_lower.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn is_in_flight_status(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Processing | JobStatus::Dispatching | JobStatus::Printing
    )
}

fn job_in_flight_updated_key(job: &Job) -> String {
    format!("inflight\0{}\0{}", format_time(job.updated_at), job.id)
}

fn webhook_due_key(item: &WebhookOutboxRecord) -> String {
    format!("due\0{}\0{:020}", item.next_attempt_at, item.id)
}

fn job_child_prefix(job_id: &str) -> String {
    format!("{job_id}\0")
}

fn job_child_key(job_id: &str, id: u64) -> String {
    format!("{job_id}\0{id:020}")
}

fn prefix_end(prefix: &str) -> String {
    format!("{prefix}{}", high_suffix())
}

fn high_suffix() -> &'static str {
    "\u{10ffff}"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn creates_job_with_events() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        db.upsert_printer("default", "system", None, true).unwrap();
        let job = db
            .create_job(CreateJobRecord {
                id: "job_test".to_string(),
                name: Some("test".to_string()),
                printer: "default".to_string(),
                original_filename: Some("a.pdf".to_string()),
                file_path: "data/files/jobs/job_test/input.pdf".to_string(),
                metadata_path: "data/files/jobs/job_test/metadata.json".to_string(),
                content_type: Some("application/pdf".to_string()),
                size_bytes: 4,
                idempotency_key: Some("idem-1".to_string()),
                webhook_url: None,
                max_attempts: 3,
            })
            .unwrap();

        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(db.list_events("job_test").unwrap().len(), 3);
        assert_eq!(
            db.find_job_by_idempotency_key("idem-1")
                .unwrap()
                .unwrap()
                .id,
            "job_test"
        );

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn rejects_unknown_printer() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        let error = db
            .create_job(CreateJobRecord {
                id: "job_test".to_string(),
                name: None,
                printer: "missing".to_string(),
                original_filename: Some("a.pdf".to_string()),
                file_path: "data/files/jobs/job_test/input.pdf".to_string(),
                metadata_path: "data/files/jobs/job_test/metadata.json".to_string(),
                content_type: Some("application/pdf".to_string()),
                size_bytes: 4,
                idempotency_key: None,
                webhook_url: None,
                max_attempts: 3,
            })
            .unwrap_err();

        assert!(error.to_string().contains("unknown or disabled printer"));

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn queued_jobs_are_ordered_by_queue_time() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        db.upsert_printer("default", "system", None, true).unwrap();
        for id in ["job_a", "job_b"] {
            db.create_job(create_job_record(id)).unwrap();
        }
        let jobs = db.queued_jobs(10).unwrap();
        assert_eq!(jobs[0].id, "job_a");
        assert_eq!(jobs[1].id, "job_b");

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn list_logs_all_source_returns_all_redb_logs() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        let base = Utc::now();

        db.insert_log(create_log_record("daemon", "daemon line", base))
            .unwrap();
        db.insert_log(create_log_record(
            "filter",
            "filter line",
            base + ChronoDuration::seconds(1),
        ))
        .unwrap();

        let logs = db.list_logs_page("all", 0, 5000, None).unwrap().logs;

        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].text, "daemon line");
        assert_eq!(logs[1].text, "filter line");

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn list_logs_filter_scans_past_recent_limit_window() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        let base = Utc::now();

        db.insert_log(create_log_record("daemon", "old needle", base))
            .unwrap();
        for i in 0..6 {
            db.insert_log(create_log_record(
                "daemon",
                &format!("new line {i}"),
                base + ChronoDuration::seconds(i + 1),
            ))
            .unwrap();
        }

        let logs = db
            .list_logs_page("daemon", 0, 1, Some("needle"))
            .unwrap()
            .logs;

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].text, "old needle");

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn list_logs_page_returns_window_and_total() {
        let db_path = temp_db_path();
        let db = Db::open(&db_path).unwrap();
        let base = Utc::now();

        for i in 0..5 {
            db.insert_log(create_log_record(
                "daemon",
                &format!("line {i}"),
                base + ChronoDuration::seconds(i),
            ))
            .unwrap();
        }

        let first = db.list_logs_page("daemon", 0, 2, None).unwrap();
        assert_eq!(first.total, 5);
        assert_eq!(first.offset, 0);
        assert_eq!(first.limit, 2);
        assert!(first.has_more);
        assert_eq!(log_texts(&first.logs), vec!["line 3", "line 4"]);

        let second = db.list_logs_page("daemon", 2, 2, None).unwrap();
        assert_eq!(second.total, 5);
        assert_eq!(second.offset, 2);
        assert_eq!(second.limit, 2);
        assert!(second.has_more);
        assert_eq!(log_texts(&second.logs), vec!["line 1", "line 2"]);

        let third = db.list_logs_page("daemon", 4, 2, None).unwrap();
        assert_eq!(third.total, 5);
        assert!(!third.has_more);
        assert_eq!(log_texts(&third.logs), vec!["line 0"]);

        drop(db);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn prune_logs_removes_old_logs_and_source_index_entries() {
        let db_path = temp_db_path();
        let backend = RedbBackend::open(&db_path).unwrap();
        let base = Utc::now();

        backend
            .insert_log(create_log_record(
                "daemon",
                "old daemon",
                base - ChronoDuration::days(10),
            ))
            .unwrap();
        backend
            .insert_log(create_log_record(
                "filter",
                "old filter",
                base - ChronoDuration::days(9),
            ))
            .unwrap();
        backend
            .insert_log(create_log_record("daemon", "new daemon", base))
            .unwrap();

        let removed = backend
            .prune_logs(base - ChronoDuration::days(7), 1_000, 10)
            .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(
            log_texts(&backend.list_logs_page("all", 0, 10, None).unwrap().logs),
            vec!["new daemon"]
        );
        let tx = backend.db.begin_read().unwrap();
        assert_eq!(row_count(&tx, LOGS), 1);
        assert_eq!(row_count(&tx, LOGS_BY_SOURCE_CREATED), 1);

        drop(tx);
        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn prune_logs_caps_total_log_records() {
        let db_path = temp_db_path();
        let backend = RedbBackend::open(&db_path).unwrap();
        let base = Utc::now();

        for i in 0..5 {
            backend
                .insert_log(create_log_record(
                    "daemon",
                    &format!("line {i}"),
                    base + ChronoDuration::seconds(i),
                ))
                .unwrap();
        }

        let removed = backend
            .prune_logs(base - ChronoDuration::days(30), 3, 10)
            .unwrap();

        assert_eq!(removed, 2);
        assert_eq!(
            log_texts(&backend.list_logs_page("daemon", 0, 10, None).unwrap().logs),
            vec!["line 2", "line 3", "line 4"]
        );
        let tx = backend.db.begin_read().unwrap();
        assert_eq!(row_count(&tx, LOGS), 3);
        assert_eq!(row_count(&tx, LOGS_BY_SOURCE_CREATED), 3);

        drop(tx);
        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn log_search_is_ascii_case_insensitive_without_lowercase_copy() {
        assert!(contains_ascii_case_insensitive("PrintDog PERF", "perf"));
        assert!(!contains_ascii_case_insensitive("PrintDog PERF", "pipe"));
    }

    #[test]
    fn recover_stale_jobs_requeues_only_still_stale_inflight_jobs() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend.create_job(create_job_record("job_stale")).unwrap();
        backend.claim_job("job_stale").unwrap().unwrap();
        force_job_updated_at(
            &backend,
            "job_stale",
            Utc::now() - ChronoDuration::seconds(30),
        );

        let recovery = backend.recover_stale_jobs(1).unwrap();
        assert_eq!(recovery.recovered, 1);
        assert!(recovery.needs_attention.is_empty());
        let job = backend.get_job("job_stale").unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(
            backend
                .list_events("job_stale")
                .unwrap()
                .last()
                .unwrap()
                .message,
            "job recovered after service restart or timeout"
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn recover_stale_jobs_rechecks_state_before_requeue() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend.create_job(create_job_record("job_done")).unwrap();
        backend.claim_job("job_done").unwrap().unwrap();
        backend.mark_dispatching("job_done").unwrap().unwrap();
        backend.mark_printing("job_done").unwrap().unwrap();
        let printing = backend.get_job("job_done").unwrap();
        backend.complete_job(&printing).unwrap().unwrap();

        insert_stale_inflight_candidate(&backend, "job_done");

        assert_eq!(backend.recover_stale_jobs(1).unwrap().recovered, 0);
        let job = backend.get_job("job_done").unwrap();
        assert_eq!(job.status, JobStatus::Completed);

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn recover_stale_jobs_preserves_cutoff_equal_inflight_index() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend.create_job(create_job_record("job_equal")).unwrap();
        backend.claim_job("job_equal").unwrap().unwrap();
        let cutoff =
            parse_stored_time(&format_time(Utc::now() - ChronoDuration::seconds(30))).unwrap();
        force_job_updated_at(&backend, "job_equal", cutoff);

        assert_eq!(
            backend.recover_stale_jobs_before(cutoff).unwrap().recovered,
            0
        );
        assert_eq!(
            backend.get_job("job_equal").unwrap().status,
            JobStatus::Processing
        );
        {
            let tx = backend.db.begin_read().unwrap();
            assert_eq!(row_count(&tx, JOBS_BY_IN_FLIGHT_UPDATED), 1);
        }

        assert_eq!(
            backend
                .recover_stale_jobs_before(cutoff + ChronoDuration::milliseconds(1))
                .unwrap()
                .recovered,
            1
        );
        assert_eq!(
            backend.get_job("job_equal").unwrap().status,
            JobStatus::Queued
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn canceled_job_is_not_revived_by_inflight_transitions() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend.create_job(create_job_record("job_cancel")).unwrap();
        let claimed = backend.claim_job("job_cancel").unwrap().unwrap();
        backend.cancel_job("job_cancel").unwrap();

        assert!(backend.mark_dispatching("job_cancel").unwrap().is_none());
        assert!(
            backend
                .fail_or_retry_job(&claimed, "printer failed")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            backend.get_job("job_cancel").unwrap().status,
            JobStatus::Canceled
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn canceled_printing_job_is_not_completed_late() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend
            .create_job(create_job_record("job_late_cancel"))
            .unwrap();
        backend.claim_job("job_late_cancel").unwrap().unwrap();
        backend
            .mark_dispatching("job_late_cancel")
            .unwrap()
            .unwrap();
        backend.mark_printing("job_late_cancel").unwrap().unwrap();
        backend.cancel_job("job_late_cancel").unwrap();

        let printing = Job {
            status: JobStatus::Printing,
            ..backend.get_job("job_late_cancel").unwrap()
        };
        assert!(backend.complete_job(&printing).unwrap().is_none());
        assert_eq!(
            backend.get_job("job_late_cancel").unwrap().status,
            JobStatus::Canceled
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn successful_stale_print_completes_requeued_same_attempt() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend
            .create_job(create_job_record("job_stale_success"))
            .unwrap();
        backend.claim_job("job_stale_success").unwrap().unwrap();
        backend
            .mark_dispatching("job_stale_success")
            .unwrap()
            .unwrap();
        let printing = backend.mark_printing("job_stale_success").unwrap().unwrap();
        force_job_updated_at(
            &backend,
            "job_stale_success",
            Utc::now() - ChronoDuration::seconds(30),
        );

        let recovery = backend
            .recover_stale_jobs_before(Utc::now() - ChronoDuration::seconds(1))
            .unwrap();
        assert_eq!(recovery.recovered, 1);
        assert_eq!(recovery.needs_attention[0].id, "job_stale_success");
        assert_eq!(
            backend.get_job("job_stale_success").unwrap().status,
            JobStatus::NeedsAttention
        );

        let completed = backend.complete_job(&printing).unwrap().unwrap();

        assert_eq!(completed.status, JobStatus::Completed);
        assert!(backend.queued_jobs(10).unwrap().is_empty());

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn needs_attention_jobs_older_than_finds_stale_attention_jobs() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend
            .create_job(create_job_record("job_needs_attention"))
            .unwrap();
        backend.claim_job("job_needs_attention").unwrap().unwrap();
        backend
            .mark_dispatching("job_needs_attention")
            .unwrap()
            .unwrap();
        backend
            .mark_printing("job_needs_attention")
            .unwrap()
            .unwrap();
        let recovery = backend
            .recover_stale_jobs_before(Utc::now() + ChronoDuration::milliseconds(1))
            .unwrap();
        assert_eq!(recovery.recovered, 1);
        let cutoff =
            parse_stored_time(&format_time(Utc::now() - ChronoDuration::seconds(30))).unwrap();
        force_job_updated_at(&backend, "job_needs_attention", cutoff);

        assert!(
            backend
                .needs_attention_jobs_older_than(cutoff, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            backend
                .needs_attention_jobs_older_than(cutoff + ChronoDuration::milliseconds(1), 10)
                .unwrap()[0]
                .id,
            "job_needs_attention"
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn terminal_jobs_older_than_preserves_cutoff_equal_terminal_index() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend
            .create_job(create_job_record("job_terminal_equal"))
            .unwrap();
        backend.claim_job("job_terminal_equal").unwrap().unwrap();
        backend
            .mark_dispatching("job_terminal_equal")
            .unwrap()
            .unwrap();
        let printing = backend
            .mark_printing("job_terminal_equal")
            .unwrap()
            .unwrap();
        backend.complete_job(&printing).unwrap().unwrap();
        let cutoff =
            parse_stored_time(&format_time(Utc::now() - ChronoDuration::seconds(30))).unwrap();
        force_job_updated_at(&backend, "job_terminal_equal", cutoff);

        assert!(
            backend
                .terminal_jobs_older_than(cutoff, 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            backend
                .terminal_jobs_older_than(cutoff + ChronoDuration::milliseconds(1), 10)
                .unwrap()[0]
                .id,
            "job_terminal_equal"
        );

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn delete_job_removes_webhook_outbox_by_job_index_entries() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        backend
            .create_job(create_job_record("job_webhook"))
            .unwrap();
        backend
            .enqueue_webhook_outbox(
                "job_webhook",
                "completed",
                "http://127.0.0.1/hook",
                false,
                "{}",
                3,
            )
            .unwrap();

        backend.delete_job("job_webhook").unwrap();

        let tx = backend.db.begin_read().unwrap();
        assert_eq!(row_count(&tx, WEBHOOK_OUTBOX), 0);
        assert_eq!(row_count(&tx, WEBHOOK_OUTBOX_BY_JOB), 0);

        drop(tx);
        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    #[test]
    fn refresh_derived_indexes_rebuilds_all_job_indexes() {
        let db_path = temp_db_path();
        let backend = backend_with_default_printer(&db_path);
        let mut queued = create_job_record("job_index_queued");
        queued.idempotency_key = Some("idem-index".to_string());
        backend.create_job(queued).unwrap();
        backend
            .create_job(create_job_record("job_index_done"))
            .unwrap();
        backend.claim_job("job_index_done").unwrap().unwrap();
        backend.mark_dispatching("job_index_done").unwrap().unwrap();
        let printing = backend.mark_printing("job_index_done").unwrap().unwrap();
        backend.complete_job(&printing).unwrap().unwrap();
        backend
            .enqueue_webhook_outbox(
                "job_index_queued",
                "queued",
                "https://example.com/hook",
                true,
                "{}",
                3,
            )
            .unwrap();

        {
            let _guard = backend.write_guard().unwrap();
            let tx = backend.db.begin_write().unwrap();
            clear_str_key_table(&tx, JOBS_BY_CREATED).unwrap();
            clear_str_key_table(&tx, JOBS_BY_STATUS_CREATED).unwrap();
            clear_str_key_table(&tx, JOBS_BY_QUEUE).unwrap();
            clear_str_key_table(&tx, JOBS_BY_TERMINAL_UPDATED).unwrap();
            clear_str_key_table(&tx, JOBS_BY_IN_FLIGHT_UPDATED).unwrap();
            clear_str_key_table(&tx, IDEMPOTENCY_KEYS).unwrap();
            clear_str_key_table(&tx, WEBHOOK_OUTBOX_BY_JOB).unwrap();
            clear_str_key_table(&tx, WEBHOOK_DUE).unwrap();
            clear_str_key_table(&tx, ATTEMPTS_BY_JOB).unwrap();
            RedbBackend::refresh_derived_indexes(&tx).unwrap();
            tx.commit().unwrap();
        }

        assert_eq!(backend.list_jobs(None, 10).unwrap().len(), 2);
        assert_eq!(backend.queued_jobs(10).unwrap()[0].id, "job_index_queued");
        assert_eq!(
            backend
                .find_job_by_idempotency_key("idem-index")
                .unwrap()
                .unwrap()
                .id,
            "job_index_queued"
        );
        assert_eq!(
            backend
                .terminal_jobs_older_than(Utc::now() + ChronoDuration::seconds(1), 10)
                .unwrap()[0]
                .id,
            "job_index_done"
        );
        assert_eq!(backend.due_webhook_outbox(10).unwrap()[0].event, "queued");
        {
            let tx = backend.db.begin_read().unwrap();
            assert_eq!(row_count(&tx, ATTEMPTS_BY_JOB), 1);
            assert_eq!(row_count(&tx, WEBHOOK_OUTBOX_BY_JOB), 1);
            assert_eq!(row_count(&tx, WEBHOOK_DUE), 1);
        }

        drop(backend);
        let _ = fs::remove_file(db_path);
    }

    fn backend_with_default_printer(path: &Path) -> RedbBackend {
        let backend = RedbBackend::open(path).unwrap();
        backend
            .upsert_printer("default", "system", None, true)
            .unwrap();
        backend
    }

    fn create_job_record(id: &str) -> CreateJobRecord {
        CreateJobRecord {
            id: id.to_string(),
            name: None,
            printer: "default".to_string(),
            original_filename: Some(format!("{id}.pdf")),
            file_path: format!("data/files/jobs/{id}/input.pdf"),
            metadata_path: format!("data/files/jobs/{id}/metadata.json"),
            content_type: Some("application/pdf".to_string()),
            size_bytes: 4,
            idempotency_key: None,
            webhook_url: None,
            max_attempts: 3,
        }
    }

    fn create_log_record(
        source: &str,
        text: &str,
        created_at: chrono::DateTime<Utc>,
    ) -> CreateLogRecord {
        CreateLogRecord {
            source: source.to_string(),
            level: "INFO".to_string(),
            target: None,
            message: text.to_string(),
            fields_json: None,
            text: text.to_string(),
            job_id: None,
            connection_id: None,
            created_at: Some(created_at),
        }
    }

    fn log_texts(logs: &[LogRecord]) -> Vec<&str> {
        logs.iter().map(|log| log.text.as_str()).collect()
    }

    fn force_job_updated_at(
        backend: &RedbBackend,
        job_id: &str,
        updated_at: chrono::DateTime<Utc>,
    ) {
        let _guard = backend.write_guard().unwrap();
        let tx = backend.db.begin_write().unwrap();
        let mut job = RedbBackend::get_job_in_write_tx(&tx, job_id).unwrap();
        RedbBackend::remove_job_indexes(&tx, &job).unwrap();
        job.updated_at = updated_at;
        RedbBackend::put_job(&tx, &job).unwrap();
        RedbBackend::insert_job_indexes(&tx, &job).unwrap();
        tx.commit().unwrap();
    }

    fn insert_stale_inflight_candidate(backend: &RedbBackend, job_id: &str) {
        let _guard = backend.write_guard().unwrap();
        let tx = backend.db.begin_write().unwrap();
        let mut job = RedbBackend::get_job_in_write_tx(&tx, job_id).unwrap();
        job.status = JobStatus::Printing;
        job.updated_at = Utc::now() - ChronoDuration::seconds(30);
        let key = job_in_flight_updated_key(&job);
        {
            let mut table = tx.open_table(JOBS_BY_IN_FLIGHT_UPDATED).unwrap();
            table.insert(key.as_str(), job.id.as_str()).unwrap();
        }
        tx.commit().unwrap();
    }

    fn row_count<K, V>(tx: &redb::ReadTransaction, table: TableDefinition<K, V>) -> usize
    where
        K: redb::Key + 'static,
        V: redb::Value + 'static,
    {
        tx.open_table(table).unwrap().iter().unwrap().count()
    }

    fn temp_db_path() -> PathBuf {
        std::env::temp_dir().join(format!("printdog-test-{}.redb", uuid::Uuid::new_v4()))
    }
}
