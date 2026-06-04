//! Lazy, idempotent `tracing` subscriber for the filter DLL.
//!
//! The filter is loaded by `PrintFilterPipelineSvc.exe` under LocalService.
//! `stdout` / `stderr` go nowhere, so unless we wire a subscriber, every
//! `tracing::info!` / `tracing::error!` call is silently dropped — leaving
//! us blind during install / spooler debugging.
//!
//! Two sinks:
//!   1. `OutputDebugStringW` — visible in Sysinternals DebugView with
//!      "Capture Global Win32" enabled. Costs nothing when no debugger is
//!      attached and works under LocalService.
//!   2. Daily-rotated file `filter-<pid>.YYYY-MM-DD.log` in the capture log
//!      directory (`[capture] log_dir`, else `%ProgramData%\PrintDog\filter`).
//!      The filename carries the PID so concurrent `PrintFilterPipelineSvc`
//!      processes never contend for the same file. Best effort — silently
//!      skipped if the directory cannot be created, because a logging failure
//!      must NEVER take the spooler down. Skipped entirely when
//!      `[capture] retention_days = 0` ("diagnostics off").
//!
//! `DllMain` MUST stay minimal (Windows loader-lock); callers invoke
//! `ensure_tracing_initialized()` or `with_tracing_initialized()` from the
//! first non-`DllMain` entrypoint instead.

#[cfg(not(windows))]
pub fn ensure_tracing_initialized() {}

#[cfg(not(windows))]
pub fn with_tracing_initialized<T>(f: impl FnOnce() -> T) -> T {
    f()
}

#[cfg(windows)]
pub use windows_impl::{ensure_tracing_initialized, with_tracing_initialized};

#[cfg(windows)]
mod windows_impl {
    use crate::core::capture;
    use std::fs::OpenOptions;
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::Layer;
    use tracing_subscriber::Registry;
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    use windows::core::PCWSTR;

    static DISPATCH: OnceLock<tracing::Dispatch> = OnceLock::new();
    /// Build this DLL's dispatcher on first use. Installing it globally is
    /// best effort; callers that need reliable logs should use
    /// [`with_tracing_initialized`] so the dispatcher is active for the current
    /// COM callback thread even if a previous DLL version already set a global
    /// subscriber.
    pub fn ensure_tracing_initialized() {
        let _ = dispatch();
    }

    pub fn with_tracing_initialized<T>(f: impl FnOnce() -> T) -> T {
        tracing::dispatcher::with_default(dispatch(), f)
    }

    type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync + 'static>;

    fn dispatch() -> &'static tracing::Dispatch {
        DISPATCH.get_or_init(build_dispatch)
    }

    fn build_dispatch() -> tracing::Dispatch {
        // Do not let a machine-wide or parent-process `RUST_LOG=warn` silence
        // filter timing logs. The DLL has its own config path, with a
        // filter-specific env override for one-off debugging.
        let env_filter = build_env_filter();

        let odbg_layer: BoxedLayer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(OutputDebugStringWriter)
            .boxed();

        let mut layers: Vec<BoxedLayer> = vec![odbg_layer];
        if should_enable_file_layer() {
            if let Some(file_layer) = try_build_file_layer() {
                layers.push(file_layer);
            }
        }

        // EnvFilter is added last so it short-circuits the debugger layer. Compose
        // the subscriber, then box it as a `Dispatch` to dodge the deeply
        // nested generic type that breaks `try_init`'s trait resolution.
        let subscriber = tracing_subscriber::registry().with(layers).with(env_filter);
        let dispatch = tracing::Dispatch::new(subscriber);
        let _ = tracing::dispatcher::set_global_default(dispatch.clone());
        dispatch
    }

    fn build_env_filter() -> EnvFilter {
        if let Ok(spec) = std::env::var("PRINTDOG_FILTER_RUST_LOG") {
            if let Ok(filter) = EnvFilter::try_new(spec) {
                return filter;
            }
        }
        let level = capture::config().log_level.as_deref().unwrap_or("info");
        EnvFilter::new(format!("printdog_filter={level},{level}"))
    }

    fn should_enable_file_layer() -> bool {
        should_enable_file_layer_for(capture::config())
    }

    fn should_enable_file_layer_for(cfg: &capture::CaptureConfig) -> bool {
        cfg.retention_days > 0 || cfg.log_dir.is_some()
    }

    fn try_build_file_layer() -> Option<BoxedLayer> {
        // `effective_log_dir` already probed writability and may have fallen
        // back to `%ProgramData%`; create_dir_all here is a cheap re-assert.
        let dir = capture::effective_log_dir();
        std::fs::create_dir_all(dir).ok()?;

        // The PID in the filename prefix keeps concurrent filter processes off
        // each other's files — `filter-<pid>.YYYY-MM-DD.log`.
        let appender = tracing_appender::rolling::RollingFileAppender::builder()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix(format!("filter-{}", std::process::id()))
            .filename_suffix("log")
            .build(dir)
            .ok()?;
        let layer: BoxedLayer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(appender)
            .boxed();
        Some(layer)
    }

    #[allow(dead_code)]
    fn write_init_probe(stage: &str) {
        let cfg = capture::config();
        let rust_log = std::env::var("RUST_LOG").unwrap_or_default();
        let filter_rust_log = std::env::var("PRINTDOG_FILTER_RUST_LOG").unwrap_or_default();
        let printdog_config = std::env::var("PRINTDOG_CONFIG").unwrap_or_default();
        let installed_config = Path::new(r"C:\printdog\printdog.toml");
        let installed_config_read = match std::fs::read_to_string(installed_config) {
            Ok(_) => "ok".to_string(),
            Err(err) => err.to_string(),
        };
        let env_config_read = if printdog_config.is_empty() {
            "<unset>".to_string()
        } else {
            match std::fs::read_to_string(&printdog_config) {
                Ok(_) => "ok".to_string(),
                Err(err) => err.to_string(),
            }
        };
        let configured_log_dir = cfg
            .log_dir
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<unset>".to_string());
        let line = format!(
            "{} [printdog_filter] tracing_init_probe stage={} pid={} effective_log_dir={} configured_log_dir={} retention_days={} log_level={} printdog_config={} printdog_config_read={} installed_config_read={} rust_log={} filter_rust_log={}\n",
            capture::local_timestamp(),
            stage,
            std::process::id(),
            capture::effective_log_dir().display(),
            configured_log_dir,
            cfg.retention_days,
            cfg.log_level.as_deref().unwrap_or("<unset>"),
            empty_as_unset(&printdog_config),
            env_config_read,
            installed_config_read,
            empty_as_unset(&rust_log),
            empty_as_unset(&filter_rust_log),
        );

        for dir in probe_dirs() {
            if append_probe_line(&dir, &line).is_ok() {
                return;
            }
        }
    }

    fn probe_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        dirs.push(capture::effective_log_dir().to_path_buf());
        if let Some(program_data) = std::env::var_os("ProgramData") {
            dirs.push(PathBuf::from(program_data).join("PrintDog").join("filter"));
        }
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            dirs.push(PathBuf::from(system_root).join("Temp").join("PrintDog"));
        }
        dirs
    }

    fn append_probe_line(dir: &Path, line: &str) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(filter_log_file_name());
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())?;
        file.flush()
    }

    fn filter_log_file_name() -> String {
        let ts = capture::local_timestamp();
        let date = if ts.len() >= 8 {
            format!("{}-{}-{}", &ts[0..4], &ts[4..6], &ts[6..8])
        } else {
            "unknown-date".to_string()
        };
        format!("filter-{}.{}.log", std::process::id(), date)
    }

    fn empty_as_unset(value: &str) -> &str {
        if value.is_empty() { "<unset>" } else { value }
    }

    /// `MakeWriter` that forwards each formatted record to `OutputDebugStringW`.
    #[derive(Clone, Copy)]
    struct OutputDebugStringWriter;

    impl<'a> MakeWriter<'a> for OutputDebugStringWriter {
        type Writer = OdbgRecord;

        fn make_writer(&'a self) -> Self::Writer {
            OdbgRecord(Vec::with_capacity(256))
        }
    }

    /// Per-record buffer. `tracing-subscriber` calls `write` then drops the
    /// writer; we flush the accumulated bytes to `OutputDebugStringW` on drop
    /// so each event becomes one debugger line.
    struct OdbgRecord(Vec<u8>);

    impl Write for OdbgRecord {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for OdbgRecord {
        fn drop(&mut self) {
            if self.0.is_empty() {
                return;
            }
            let s = String::from_utf8_lossy(&self.0);
            let mut wide: Vec<u16> = s.encode_utf16().collect();
            wide.push(0);
            // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that lives for
            // the duration of the call. OutputDebugStringW only reads it.
            unsafe {
                OutputDebugStringW(PCWSTR(wide.as_ptr()));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn ensure_tracing_initialized_is_idempotent() {
            // Hammer it from multiple threads to confirm no double-init panic
            // and that a real subscriber gets installed.
            let handles: Vec<_> = (0..8)
                .map(|_| std::thread::spawn(ensure_tracing_initialized))
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            // After init, a log call must not panic.
            tracing::info!("tracing_init smoke");
        }

        #[test]
        fn with_tracing_initialized_runs_closure() {
            let value = with_tracing_initialized(|| {
                tracing::info!("tracing_init local dispatch smoke");
                42
            });
            assert_eq!(value, 42);
        }

        #[test]
        fn file_layer_is_enabled_when_capture_log_dir_is_set() {
            let cfg = capture::CaptureConfig {
                log_dir: Some(PathBuf::from("D:/PrintDogLogs")),
                retention_days: 0,
                ..Default::default()
            };
            assert!(should_enable_file_layer_for(&cfg));
        }

        #[test]
        fn file_layer_is_enabled_when_retention_is_positive() {
            let cfg = capture::CaptureConfig {
                retention_days: 7,
                ..Default::default()
            };
            assert!(should_enable_file_layer_for(&cfg));
        }

        #[test]
        fn file_layer_stays_off_for_default_capture_config() {
            assert!(!should_enable_file_layer_for(
                &capture::CaptureConfig::default()
            ));
        }

        #[test]
        fn filter_log_file_name_uses_filter_prefix_and_log_suffix() {
            let name = filter_log_file_name();
            assert!(name.starts_with(&format!("filter-{}.", std::process::id())));
            assert!(name.ends_with(".log"));
        }
    }
}
