use crate::db::Db;
use crate::models::CreateLogRecord;
use chrono::Utc;
use serde_json::{Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

const LOG_QUEUE_CAPACITY: usize = 8_192;

static SINK: OnceLock<Mutex<Option<mpsc::SyncSender<CreateLogRecord>>>> = OnceLock::new();
static DROPPED_LOG_RECORDS: AtomicU64 = AtomicU64::new(0);

pub fn layer() -> DbLogLayer {
    DbLogLayer
}

pub fn install(db: Db) {
    let (tx, rx) = mpsc::sync_channel::<CreateLogRecord>(LOG_QUEUE_CAPACITY);
    let slot = SINK.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(tx);
    }
    std::thread::spawn(move || {
        for record in rx {
            if let Err(err) = db.insert_log(record.clone()) {
                write_fallback_log(&format!(
                    "{} db_log_insert_failed error={} record={:?}\n",
                    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    err,
                    record
                ));
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueLogError {
    NotInstalled,
    Closed,
    Full { dropped: u64 },
}

pub fn enqueue(record: CreateLogRecord) -> Result<(), EnqueueLogError> {
    let Some(sender) = current_sender() else {
        return Err(EnqueueLogError::NotInstalled);
    };
    send_record(sender, record)
}

fn send_record(
    sender: mpsc::SyncSender<CreateLogRecord>,
    record: CreateLogRecord,
) -> Result<(), EnqueueLogError> {
    match sender.try_send(record) {
        Ok(()) => Ok(()),
        Err(mpsc::TrySendError::Full(_)) => {
            let dropped = DROPPED_LOG_RECORDS.fetch_add(1, Ordering::Relaxed) + 1;
            Err(EnqueueLogError::Full { dropped })
        }
        Err(mpsc::TrySendError::Disconnected(_)) => Err(EnqueueLogError::Closed),
    }
}

#[cfg(test)]
fn dropped_log_records() -> u64 {
    DROPPED_LOG_RECORDS.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug)]
pub struct DbLogLayer;

impl<S> Layer<S> for DbLogLayer
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(sender) = current_sender() else {
            return;
        };
        let meta = event.metadata();
        let mut visitor = LogVisitor::default();
        event.record(&mut visitor);
        let fields = Value::Object(visitor.fields.clone());
        let fields_json = if visitor.fields.is_empty() {
            None
        } else {
            Some(fields.to_string())
        };
        let message = visitor
            .message
            .clone()
            .unwrap_or_else(|| meta.name().to_string());
        let created_at = Utc::now();
        let record = CreateLogRecord {
            source: if meta.target().starts_with("printdog_filter") {
                "filter".to_string()
            } else {
                "daemon".to_string()
            },
            level: level_name(meta.level()).to_string(),
            target: Some(meta.target().to_string()),
            text: render_text(created_at, meta.level(), &message, &visitor.fields),
            message,
            fields_json,
            job_id: visitor.lookup_string("job_id"),
            connection_id: visitor.lookup_string("connection_id"),
            created_at: Some(created_at),
        };
        match send_record(sender, record) {
            Ok(()) | Err(EnqueueLogError::Full { .. }) => {}
            Err(EnqueueLogError::NotInstalled | EnqueueLogError::Closed) => {
                write_fallback_log(&format!(
                    "{} db_log_channel_closed message={}\n",
                    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    meta.name()
                ));
            }
        }
    }
}

fn current_sender() -> Option<mpsc::SyncSender<CreateLogRecord>> {
    SINK.get()
        .and_then(|slot| slot.lock().ok().and_then(|slot| slot.clone()))
}

fn level_name(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARN",
        Level::INFO => "INFO",
        Level::DEBUG => "DEBUG",
        Level::TRACE => "TRACE",
    }
}

fn render_text(
    created_at: chrono::DateTime<Utc>,
    level: &Level,
    message: &str,
    fields: &Map<String, Value>,
) -> String {
    let mut text = format!(
        "{} {} {}",
        created_at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        level_name(level),
        message
    );
    for (key, value) in fields {
        if key == "message" {
            continue;
        }
        text.push(' ');
        text.push_str(key);
        text.push('=');
        text.push_str(&field_value_to_text(value));
    }
    text
}

fn field_value_to_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn write_fallback_log(line: &str) {
    let path = fallback_log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

fn fallback_log_path() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("PrintDog")
        .join("db-log-fallback.log")
}

#[derive(Default)]
struct LogVisitor {
    fields: Map<String, Value>,
    message: Option<String>,
}

impl LogVisitor {
    fn insert(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = Some(field_value_to_text(&value));
        }
        self.fields.insert(field.name().to_string(), value);
    }

    fn lookup_string(&self, key: &str) -> Option<String> {
        self.fields.get(key).map(field_value_to_text)
    }
}

impl Visit for LogVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.insert(
            field,
            Value::String(trim_debug_string(format!("{value:?}"))),
        );
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Value::Number(value.into()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Value::String(value.to_string()));
    }
}

fn trim_debug_string(value: String) -> String {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(&value)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_record() -> CreateLogRecord {
        CreateLogRecord {
            source: "filter".to_string(),
            level: "INFO".to_string(),
            target: Some("printdog_filter".to_string()),
            message: "filter print job timing".to_string(),
            fields_json: None,
            text: "filter print job timing total_ms=1".to_string(),
            job_id: None,
            connection_id: None,
            created_at: None,
        }
    }

    #[test]
    fn send_record_reports_full_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel(0);
        let before = dropped_log_records();

        let err = send_record(tx, log_record()).unwrap_err();

        assert!(matches!(err, EnqueueLogError::Full { .. }));
        assert_eq!(dropped_log_records(), before + 1);
    }

    #[test]
    fn send_record_reports_closed_receiver() {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);

        let err = send_record(tx, log_record()).unwrap_err();

        assert_eq!(err, EnqueueLogError::Closed);
    }
}
