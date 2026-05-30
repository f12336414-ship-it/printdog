use crate::config::PrinterConfig;
use crate::models::{
    CreateCaptureJobRecord, CreateJobRecord, Job, JobEvent, JobStatus, Printer,
    WebhookDeliveryRecord, WebhookOutboxItem, format_time, now, parse_time,
};
use anyhow::{Context, Result, anyhow};
use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create database dir {}", parent.display()))?;
        }

        let conn = Connection::open(path)
            .with_context(|| format!("failed to open database {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(30))?;
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            "#,
        )?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn seed_printers(&self, printers: &[PrinterConfig]) -> Result<()> {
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

    pub fn upsert_printer(
        &self,
        name: &str,
        driver: &str,
        uri: Option<&str>,
        enabled: bool,
    ) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            INSERT INTO printers (name, driver, uri, enabled, created_at, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?5)
            ON CONFLICT(name) DO UPDATE SET
                driver = excluded.driver,
                uri = excluded.uri,
                enabled = excluded.enabled,
                updated_at = excluded.updated_at
            "#,
            params![name, driver, uri, enabled as i64, timestamp],
        )?;
        Ok(())
    }

    pub fn require_enabled_printer(&self, name: &str) -> Result<()> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("printer is required"));
        }
        let conn = self.lock()?;
        let exists = conn
            .query_row(
                "SELECT 1 FROM printers WHERE name = ?1 AND enabled = 1",
                params![trimmed],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if exists {
            Ok(())
        } else {
            Err(anyhow!("unknown or disabled printer: {trimmed}"))
        }
    }

    pub fn create_job(&self, record: CreateJobRecord) -> Result<Job> {
        self.require_enabled_printer(&record.printer)?;
        let timestamp = format_time(now());
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;

        tx.execute(
            r#"
            INSERT INTO jobs (
                id, name, printer, status, original_filename, file_path, metadata_path,
                content_type, size_bytes, idempotency_key, webhook_url, attempts, max_attempts,
                last_error, created_at, updated_at, queued_at, started_at, completed_at, canceled_at
            )
            VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, 0, ?12,
                NULL, ?13, ?13, ?13, NULL, NULL, NULL
            )
            "#,
            params![
                &record.id,
                record.name.as_deref(),
                &record.printer,
                JobStatus::Queued.as_str(),
                record.original_filename.as_deref(),
                &record.file_path,
                &record.metadata_path,
                record.content_type.as_deref(),
                record.size_bytes,
                record.idempotency_key.as_deref(),
                record.webhook_url.as_deref(),
                record.max_attempts,
                &timestamp
            ],
        )?;

        insert_event_tx(
            &tx,
            &record.id,
            JobStatus::Received,
            "job received",
            None,
            &timestamp,
        )?;
        insert_event_tx(
            &tx,
            &record.id,
            JobStatus::Stored,
            "file stored",
            None,
            &timestamp,
        )?;
        insert_event_tx(
            &tx,
            &record.id,
            JobStatus::Queued,
            "job queued",
            None,
            &timestamp,
        )?;

        tx.commit()?;
        drop(conn);
        self.get_job(&record.id)
    }

    /// Insert a capture-mode job that is already `completed`: the PDF has
    /// been written to `[capture].pdf_dir` by the caller, so there is no
    /// internal storage, no `queued` state, and the worker never touches it
    /// (it only claims `queued`). Records output path/hash + the overwritten
    /// file's stats for traceability.
    pub fn create_completed_capture_job(&self, record: CreateCaptureJobRecord) -> Result<Job> {
        let timestamp = format_time(now());
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;

        tx.execute(
            r#"
            INSERT INTO jobs (
                id, name, printer, status, original_filename, file_path, metadata_path,
                content_type, size_bytes, idempotency_key, webhook_url, attempts, max_attempts,
                last_error, created_at, updated_at, queued_at, started_at, completed_at, canceled_at,
                storage_mode, output_path, output_filename, output_sha256,
                previous_output_exists, previous_output_size_bytes, previous_output_sha256,
                previous_output_modified_at, source_job_name, source_document_name
            )
            VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, '',
                'application/pdf', ?7, NULL, ?8, 0, 0,
                NULL, ?9, ?9, NULL, NULL, ?9, NULL,
                'capture_pdf_dir', ?6, ?5, ?10,
                ?11, ?12, ?13,
                ?14, ?15, ?16
            )
            "#,
            params![
                &record.id,
                record.name.as_deref(),
                &record.printer,
                JobStatus::Completed.as_str(),
                &record.output_filename,
                &record.output_path,
                record.size_bytes,
                record.webhook_url.as_deref(),
                &timestamp,
                &record.output_sha256,
                record.previous_output_exists as i64,
                record.previous_output_size_bytes,
                record.previous_output_sha256.as_deref(),
                record.previous_output_modified_at.as_deref(),
                record.source_job_name.as_deref(),
                record.source_document_name.as_deref(),
            ],
        )?;

        insert_event_tx(
            &tx,
            &record.id,
            JobStatus::Received,
            "capture job received",
            None,
            &timestamp,
        )?;
        insert_event_tx(
            &tx,
            &record.id,
            JobStatus::Completed,
            "capture PDF written to business directory",
            None,
            &timestamp,
        )?;

        tx.commit()?;
        drop(conn);
        self.get_job(&record.id)
    }

    pub fn find_job_by_idempotency_key(&self, key: &str) -> Result<Option<Job>> {
        let conn = self.lock()?;
        let job = conn
            .query_row(
                "SELECT * FROM jobs WHERE idempotency_key = ?1",
                params![key],
                row_to_job,
            )
            .optional()?;
        Ok(job)
    }

    pub fn get_job(&self, id: &str) -> Result<Job> {
        let conn = self.lock()?;
        conn.query_row("SELECT * FROM jobs WHERE id = ?1", params![id], row_to_job)
            .optional()?
            .ok_or_else(|| anyhow!("job not found: {id}"))
    }

    pub fn list_jobs(&self, status: Option<JobStatus>, limit: usize) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 500) as i64;
        let conn = self.lock()?;

        if let Some(status) = status {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM jobs
                WHERE status = ?1
                ORDER BY created_at DESC
                LIMIT ?2
                "#,
            )?;
            let jobs = stmt
                .query_map(params![status.as_str(), limit], row_to_job)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(jobs)
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM jobs
                ORDER BY created_at DESC
                LIMIT ?1
                "#,
            )?;
            let jobs = stmt
                .query_map(params![limit], row_to_job)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(jobs)
        }
    }

    pub fn list_events(&self, job_id: &str) -> Result<Vec<JobEvent>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, job_id, status, message, details_json, created_at
            FROM job_events
            WHERE job_id = ?1
            ORDER BY id ASC
            "#,
        )?;
        let events = stmt
            .query_map(params![job_id], row_to_event)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(events)
    }

    pub fn list_printers(&self) -> Result<Vec<Printer>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT name, driver, uri, enabled, created_at, updated_at
            FROM printers
            ORDER BY name ASC
            "#,
        )?;
        let printers = stmt
            .query_map([], row_to_printer)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(printers)
    }

    pub fn terminal_jobs_older_than(
        &self,
        cutoff: chrono::DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Job>> {
        let cutoff = format_time(cutoff);
        let limit = limit.clamp(1, 1_000) as i64;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM jobs
            WHERE status IN ('completed', 'failed', 'canceled')
              AND updated_at < ?1
            ORDER BY updated_at ASC
            LIMIT ?2
            "#,
        )?;
        let jobs = stmt
            .query_map(params![cutoff, limit], row_to_job)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(jobs)
    }

    pub fn delete_job(&self, job_id: &str) -> Result<()> {
        let conn = self.lock()?;
        conn.execute("DELETE FROM jobs WHERE id = ?1", params![job_id])?;
        Ok(())
    }

    pub fn set_status(
        &self,
        job_id: &str,
        status: JobStatus,
        message: &str,
        details_json: Option<&str>,
        last_error: Option<&str>,
    ) -> Result<Job> {
        let timestamp = format_time(now());
        let queued_at = (status == JobStatus::Queued).then(|| timestamp.clone());
        let started_at = matches!(
            status,
            JobStatus::Processing | JobStatus::Dispatching | JobStatus::Printing
        )
        .then(|| timestamp.clone());
        let completed_at = (status == JobStatus::Completed).then(|| timestamp.clone());
        let canceled_at = (status == JobStatus::Canceled).then(|| timestamp.clone());

        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let changed = tx.execute(
            r#"
            UPDATE jobs
            SET
                status = ?1,
                updated_at = ?2,
                queued_at = COALESCE(?3, queued_at),
                started_at = COALESCE(?4, started_at),
                completed_at = COALESCE(?5, completed_at),
                canceled_at = COALESCE(?6, canceled_at),
                last_error = ?7
            WHERE id = ?8
            "#,
            params![
                status.as_str(),
                timestamp,
                queued_at,
                started_at,
                completed_at,
                canceled_at,
                last_error,
                job_id
            ],
        )?;
        if changed == 0 {
            return Err(anyhow!("job not found: {job_id}"));
        }
        insert_event_tx(&tx, job_id, status, message, details_json, &timestamp)?;
        tx.commit()?;
        drop(conn);
        self.get_job(job_id)
    }

    pub fn cancel_job(&self, job_id: &str) -> Result<Job> {
        let job = self.get_job(job_id)?;
        if job.status.is_terminal() {
            return Ok(job);
        }
        self.set_status(job_id, JobStatus::Canceled, "job canceled", None, None)
    }

    pub fn retry_job(&self, job_id: &str) -> Result<Job> {
        let job = self.get_job(job_id)?;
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
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        tx.execute(
            r#"
            UPDATE jobs
            SET
                status = ?1,
                attempts = 0,
                last_error = NULL,
                queued_at = ?2,
                started_at = NULL,
                completed_at = NULL,
                canceled_at = NULL,
                updated_at = ?2
            WHERE id = ?3
            "#,
            params![JobStatus::Queued.as_str(), timestamp, job_id],
        )?;
        insert_event_tx(
            &tx,
            job_id,
            JobStatus::Queued,
            "job queued for retry",
            None,
            &timestamp,
        )?;
        tx.commit()?;
        drop(conn);
        self.get_job(job_id)
    }

    pub fn recover_stale_jobs(&self, processing_timeout_secs: i64) -> Result<usize> {
        let cutoff = Utc::now() - ChronoDuration::seconds(processing_timeout_secs.max(1));
        let cutoff = format_time(cutoff);
        let ids = {
            let conn = self.lock()?;
            let mut stmt = conn.prepare(
                r#"
                SELECT id
                FROM jobs
                WHERE status IN ('processing', 'dispatching', 'printing')
                  AND updated_at < ?1
                "#,
            )?;
            stmt.query_map(params![cutoff], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };

        for id in &ids {
            self.set_status(
                id,
                JobStatus::Queued,
                "job recovered after service restart or timeout",
                None,
                Some("recovered stale in-flight job"),
            )?;
        }

        Ok(ids.len())
    }

    pub fn queued_jobs(&self, limit: usize) -> Result<Vec<Job>> {
        let limit = limit.clamp(1, 500) as i64;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM jobs
            WHERE status = 'queued'
            ORDER BY queued_at ASC, created_at ASC
            LIMIT ?1
            "#,
        )?;
        let jobs = stmt
            .query_map(params![limit], row_to_job)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(jobs)
    }

    pub fn claim_job(&self, job_id: &str) -> Result<Option<Job>> {
        let timestamp = format_time(now());
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let current = tx
            .query_row(
                "SELECT * FROM jobs WHERE id = ?1 AND status = 'queued'",
                params![job_id],
                row_to_job,
            )
            .optional()?;

        let Some(current) = current else {
            tx.commit()?;
            return Ok(None);
        };

        let attempt_no = current.attempts + 1;
        let changed = tx.execute(
            r#"
            UPDATE jobs
            SET status = ?1, attempts = ?2, updated_at = ?3, started_at = ?3, last_error = NULL
            WHERE id = ?4 AND status = 'queued'
            "#,
            params![
                JobStatus::Processing.as_str(),
                attempt_no,
                timestamp,
                job_id
            ],
        )?;
        if changed == 0 {
            tx.commit()?;
            return Ok(None);
        }
        insert_event_tx(
            &tx,
            job_id,
            JobStatus::Processing,
            "worker claimed job",
            None,
            &timestamp,
        )?;
        tx.execute(
            r#"
            INSERT INTO job_attempts (job_id, attempt_no, status, started_at, finished_at, error)
            VALUES (?1, ?2, ?3, ?4, NULL, NULL)
            "#,
            params![
                job_id,
                attempt_no,
                JobStatus::Processing.as_str(),
                timestamp
            ],
        )?;
        tx.commit()?;
        drop(conn);
        Ok(Some(self.get_job(job_id)?))
    }

    pub fn complete_job(&self, job_id: &str) -> Result<Job> {
        self.finish_attempt(job_id, JobStatus::Completed, None)?;
        self.set_status(job_id, JobStatus::Completed, "job completed", None, None)
    }

    pub fn cancel_current_attempt(&self, job_id: &str) -> Result<()> {
        self.finish_attempt(
            job_id,
            JobStatus::Canceled,
            Some("job canceled while processing"),
        )
    }

    pub fn fail_or_retry_job(&self, job: &Job, error: &str) -> Result<Job> {
        self.finish_attempt(job.id.as_str(), JobStatus::Failed, Some(error))?;
        if job.attempts < job.max_attempts {
            let details = serde_json::json!({
                "attempt": job.attempts,
                "max_attempts": job.max_attempts
            })
            .to_string();
            self.set_status(
                &job.id,
                JobStatus::Queued,
                "print attempt failed; job queued for retry",
                Some(&details),
                Some(error),
            )
        } else {
            let details = serde_json::json!({
                "attempt": job.attempts,
                "max_attempts": job.max_attempts
            })
            .to_string();
            self.set_status(
                &job.id,
                JobStatus::Failed,
                "job failed",
                Some(&details),
                Some(error),
            )
        }
    }

    pub fn mark_dispatching(&self, job_id: &str) -> Result<Job> {
        self.set_status(
            job_id,
            JobStatus::Dispatching,
            "dispatching to print adapter",
            None,
            None,
        )
    }

    pub fn mark_printing(&self, job_id: &str) -> Result<Job> {
        self.set_status(
            job_id,
            JobStatus::Printing,
            "print command started",
            None,
            None,
        )
    }

    pub fn record_webhook_delivery(&self, delivery: WebhookDeliveryRecord) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            INSERT INTO webhook_deliveries (
                job_id, event, url, attempt, status_code, response_body, error, created_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
            "#,
            params![
                delivery.job_id,
                delivery.event,
                delivery.url,
                delivery.attempt,
                delivery.status_code,
                delivery.response_body,
                delivery.error,
                timestamp
            ],
        )?;
        Ok(())
    }

    pub fn enqueue_webhook_outbox(
        &self,
        job_id: &str,
        event: &str,
        url: &str,
        payload_json: &str,
        max_attempts: i64,
    ) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            INSERT INTO webhook_outbox (
                job_id, event, url, payload_json, status, attempts, max_attempts,
                next_attempt_at, last_error, created_at, updated_at, delivered_at
            )
            VALUES (?1, ?2, ?3, ?4, 'pending', 0, ?5, ?6, NULL, ?6, ?6, NULL)
            "#,
            params![
                job_id,
                event,
                url,
                payload_json,
                max_attempts.max(1),
                timestamp
            ],
        )?;
        Ok(())
    }

    pub fn due_webhook_outbox(&self, limit: usize) -> Result<Vec<WebhookOutboxItem>> {
        let limit = limit.clamp(1, 500) as i64;
        let timestamp = format_time(now());
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            r#"
            SELECT id, job_id, event, url, payload_json, attempts, max_attempts, next_attempt_at
            FROM webhook_outbox
            WHERE status = 'pending' AND next_attempt_at <= ?1
            ORDER BY next_attempt_at ASC, id ASC
            LIMIT ?2
            "#,
        )?;
        let items = stmt
            .query_map(params![timestamp, limit], row_to_webhook_outbox)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(items)
    }

    pub fn mark_webhook_outbox_delivered(&self, id: i64) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            UPDATE webhook_outbox
            SET status = 'delivered',
                updated_at = ?1,
                delivered_at = ?1,
                last_error = NULL
            WHERE id = ?2
            "#,
            params![timestamp, id],
        )?;
        Ok(())
    }

    pub fn mark_webhook_outbox_retry(
        &self,
        id: i64,
        attempts: i64,
        next_attempt_at: chrono::DateTime<Utc>,
        error: &str,
    ) -> Result<()> {
        let timestamp = format_time(now());
        let next_attempt_at = format_time(next_attempt_at);
        let conn = self.lock()?;
        conn.execute(
            r#"
            UPDATE webhook_outbox
            SET attempts = ?1,
                next_attempt_at = ?2,
                last_error = ?3,
                updated_at = ?4
            WHERE id = ?5
            "#,
            params![attempts, next_attempt_at, error, timestamp, id],
        )?;
        Ok(())
    }

    pub fn mark_webhook_outbox_failed(&self, id: i64, attempts: i64, error: &str) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            UPDATE webhook_outbox
            SET status = 'failed',
                attempts = ?1,
                last_error = ?2,
                updated_at = ?3
            WHERE id = ?4
            "#,
            params![attempts, error, timestamp, id],
        )?;
        Ok(())
    }

    fn finish_attempt(&self, job_id: &str, status: JobStatus, error: Option<&str>) -> Result<()> {
        let timestamp = format_time(now());
        let conn = self.lock()?;
        conn.execute(
            r#"
            UPDATE job_attempts
            SET status = ?1, finished_at = ?2, error = ?3
            WHERE id = (
                SELECT id
                FROM job_attempts
                WHERE job_id = ?4
                ORDER BY id DESC
                LIMIT 1
            )
            "#,
            params![status.as_str(), timestamp, error, job_id],
        )?;
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.lock()?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                name TEXT,
                printer TEXT NOT NULL,
                status TEXT NOT NULL,
                original_filename TEXT,
                file_path TEXT NOT NULL,
                metadata_path TEXT NOT NULL,
                content_type TEXT,
                size_bytes INTEGER NOT NULL,
                idempotency_key TEXT UNIQUE,
                webhook_url TEXT,
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL DEFAULT 3,
                last_error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                queued_at TEXT,
                started_at TEXT,
                completed_at TEXT,
                canceled_at TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_jobs_status_queue
                ON jobs(status, queued_at, created_at);

            CREATE TABLE IF NOT EXISTS job_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                status TEXT NOT NULL,
                message TEXT NOT NULL,
                details_json TEXT,
                created_at TEXT NOT NULL,
                FOREIGN KEY(job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_job_events_job_id
                ON job_events(job_id, id);

            CREATE TABLE IF NOT EXISTS printers (
                name TEXT PRIMARY KEY,
                driver TEXT NOT NULL,
                uri TEXT,
                enabled INTEGER NOT NULL DEFAULT 1,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS job_attempts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                attempt_no INTEGER NOT NULL,
                status TEXT NOT NULL,
                started_at TEXT NOT NULL,
                finished_at TEXT,
                error TEXT,
                FOREIGN KEY(job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_job_attempts_job_id
                ON job_attempts(job_id, attempt_no);

            CREATE TABLE IF NOT EXISTS webhook_deliveries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                event TEXT NOT NULL,
                url TEXT NOT NULL,
                attempt INTEGER NOT NULL,
                status_code INTEGER,
                response_body TEXT,
                error TEXT,
                created_at TEXT NOT NULL,
                FOREIGN KEY(job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_job_id
                ON webhook_deliveries(job_id, id);

            CREATE TABLE IF NOT EXISTS webhook_outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                event TEXT NOT NULL,
                url TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                max_attempts INTEGER NOT NULL DEFAULT 3,
                next_attempt_at TEXT NOT NULL,
                last_error TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                delivered_at TEXT,
                FOREIGN KEY(job_id) REFERENCES jobs(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_webhook_outbox_due
                ON webhook_outbox(status, next_attempt_at, id);

            CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at TEXT NOT NULL
            );

            INSERT OR IGNORE INTO schema_migrations (version, name, applied_at)
            VALUES (1, 'initial_schema', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));
            "#,
        )?;

        // v2 — capture-mode columns on `jobs`. Added idempotently (skip when
        // the column already exists) so both fresh and pre-existing databases
        // converge without a real migration runner.
        ensure_column(
            &conn,
            "jobs",
            "storage_mode",
            "TEXT NOT NULL DEFAULT 'internal'",
        )?;
        ensure_column(&conn, "jobs", "output_path", "TEXT")?;
        ensure_column(&conn, "jobs", "output_filename", "TEXT")?;
        ensure_column(&conn, "jobs", "output_sha256", "TEXT")?;
        ensure_column(&conn, "jobs", "previous_output_exists", "INTEGER")?;
        ensure_column(&conn, "jobs", "previous_output_size_bytes", "INTEGER")?;
        ensure_column(&conn, "jobs", "previous_output_sha256", "TEXT")?;
        ensure_column(&conn, "jobs", "previous_output_modified_at", "TEXT")?;
        ensure_column(&conn, "jobs", "source_job_name", "TEXT")?;
        ensure_column(&conn, "jobs", "source_document_name", "TEXT")?;
        conn.execute(
            r#"
            INSERT OR IGNORE INTO schema_migrations (version, name, applied_at)
            VALUES (2, 'capture_mode_columns', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            "#,
            [],
        )?;
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|err| anyhow!("database lock poisoned: {err}"))
    }
}

fn insert_event_tx(
    tx: &Transaction<'_>,
    job_id: &str,
    status: JobStatus,
    message: &str,
    details_json: Option<&str>,
    timestamp: &str,
) -> Result<()> {
    tx.execute(
        r#"
        INSERT INTO job_events (job_id, status, message, details_json, created_at)
        VALUES (?1, ?2, ?3, ?4, ?5)
        "#,
        params![job_id, status.as_str(), message, details_json, timestamp],
    )?;
    Ok(())
}

fn row_to_job(row: &Row<'_>) -> rusqlite::Result<Job> {
    let status: String = row.get("status")?;
    let created_at: String = row.get("created_at")?;
    let updated_at: String = row.get("updated_at")?;
    Ok(Job {
        id: row.get("id")?,
        name: row.get("name")?,
        printer: row.get("printer")?,
        status: parse_status(&status)?,
        original_filename: row.get("original_filename")?,
        file_path: row.get("file_path")?,
        metadata_path: row.get("metadata_path")?,
        content_type: row.get("content_type")?,
        size_bytes: row.get("size_bytes")?,
        idempotency_key: row.get("idempotency_key")?,
        webhook_url: row.get("webhook_url")?,
        attempts: row.get("attempts")?,
        max_attempts: row.get("max_attempts")?,
        last_error: row.get("last_error")?,
        created_at: parse_sql_time(&created_at)?,
        updated_at: parse_sql_time(&updated_at)?,
        queued_at: optional_time(row, "queued_at")?,
        started_at: optional_time(row, "started_at")?,
        completed_at: optional_time(row, "completed_at")?,
        canceled_at: optional_time(row, "canceled_at")?,
        storage_mode: row.get("storage_mode")?,
        output_path: row.get("output_path")?,
        output_filename: row.get("output_filename")?,
        output_sha256: row.get("output_sha256")?,
        previous_output_exists: optional_bool(row, "previous_output_exists")?,
        previous_output_size_bytes: row.get("previous_output_size_bytes")?,
        previous_output_sha256: row.get("previous_output_sha256")?,
        previous_output_modified_at: row.get("previous_output_modified_at")?,
        source_job_name: row.get("source_job_name")?,
        source_document_name: row.get("source_document_name")?,
    })
}

fn row_to_event(row: &Row<'_>) -> rusqlite::Result<JobEvent> {
    let status: String = row.get("status")?;
    let created_at: String = row.get("created_at")?;
    Ok(JobEvent {
        id: row.get("id")?,
        job_id: row.get("job_id")?,
        status: parse_status(&status)?,
        message: row.get("message")?,
        details_json: row.get("details_json")?,
        created_at: parse_sql_time(&created_at)?,
    })
}

fn row_to_printer(row: &Row<'_>) -> rusqlite::Result<Printer> {
    let created_at: String = row.get("created_at")?;
    let updated_at: String = row.get("updated_at")?;
    let enabled: i64 = row.get("enabled")?;
    Ok(Printer {
        name: row.get("name")?,
        driver: row.get("driver")?,
        uri: row.get("uri")?,
        enabled: enabled != 0,
        created_at: parse_sql_time(&created_at)?,
        updated_at: parse_sql_time(&updated_at)?,
    })
}

fn row_to_webhook_outbox(row: &Row<'_>) -> rusqlite::Result<WebhookOutboxItem> {
    let next_attempt_at: String = row.get("next_attempt_at")?;
    Ok(WebhookOutboxItem {
        id: row.get("id")?,
        job_id: row.get("job_id")?,
        event: row.get("event")?,
        url: row.get("url")?,
        payload_json: row.get("payload_json")?,
        attempts: row.get("attempts")?,
        max_attempts: row.get("max_attempts")?,
        next_attempt_at: parse_sql_time(&next_attempt_at)?,
    })
}

fn parse_status(value: &str) -> rusqlite::Result<JobStatus> {
    JobStatus::from_str(value).map_err(|err| conversion_error(err.to_string()))
}

fn parse_sql_time(value: &str) -> rusqlite::Result<chrono::DateTime<Utc>> {
    parse_time(value).map_err(|err| conversion_error(err.to_string()))
}

fn optional_time(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<chrono::DateTime<Utc>>> {
    let value: Option<String> = row.get(column)?;
    value.as_deref().map(parse_sql_time).transpose()
}

fn optional_bool(row: &Row<'_>, column: &str) -> rusqlite::Result<Option<bool>> {
    let value: Option<i64> = row.get(column)?;
    Ok(value.map(|v| v != 0))
}

/// Add `column` to `table` if it does not already exist. Idempotent so both
/// fresh and pre-existing databases converge. `table`/`column`/`decl` are
/// compile-time literals from this module, never user input, so the inline
/// formatting is safe.
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let existing: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    if !existing.iter().any(|name| name == column) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"),
            [],
        )?;
    }
    Ok(())
}

fn conversion_error(message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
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

        let _ = fs::remove_file(db_path);
    }

    fn temp_db_path() -> PathBuf {
        std::env::temp_dir().join(format!("printdog-test-{}.db", uuid::Uuid::new_v4()))
    }
}
