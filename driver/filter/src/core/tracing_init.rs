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
//!   2. Daily-rotated file at `%ProgramData%\PrintDog\filter\filter-YYYY-MM-DD`
//!      (best effort — silently skipped if the directory cannot be created,
//!      because a logging failure must NEVER take the spooler down).
//!
//! Init is gated behind `std::sync::Once`. `DllMain` MUST stay minimal
//! (Windows loader-lock); callers invoke `ensure_tracing_initialized()` from
//! the first non-`DllMain` entrypoint instead.

#[cfg(not(windows))]
pub fn ensure_tracing_initialized() {}

#[cfg(windows)]
pub use windows_impl::ensure_tracing_initialized;

#[cfg(windows)]
mod windows_impl {
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::sync::{Mutex, Once};
    use tracing_subscriber::EnvFilter;
    use tracing_subscriber::Layer;
    use tracing_subscriber::Registry;
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;
    use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
    use windows::core::PCWSTR;

    static INIT: Once = Once::new();
    /// Held for the process lifetime so the appender's background thread
    /// keeps flushing. Dropping it would close the file mid-job. The `Mutex`
    /// makes the static `Sync`; it is touched once during init.
    static FILE_GUARD: Mutex<Option<tracing_appender::non_blocking::WorkerGuard>> =
        Mutex::new(None);

    /// Initialize the global tracing subscriber on first call. Subsequent
    /// calls are no-ops (per `Once` semantics) so it is safe to invoke from
    /// every COM entrypoint.
    pub fn ensure_tracing_initialized() {
        INIT.call_once(install_subscriber);
    }

    type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync + 'static>;

    fn install_subscriber() {
        let env_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("printdog_filter=info,info"));

        let odbg_layer: BoxedLayer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(OutputDebugStringWriter)
            .boxed();

        let mut layers: Vec<BoxedLayer> = vec![odbg_layer];

        // File sink is best-effort: if ProgramData is unwritable (locked-down
        // host, AV interference) we keep the OutputDebugString sink alive.
        if let Some((file_layer, guard)) = try_build_file_layer() {
            if let Ok(mut slot) = FILE_GUARD.lock() {
                *slot = Some(guard);
            }
            layers.push(file_layer);
        }

        // EnvFilter is added last so it short-circuits both layers. Compose
        // the subscriber, then box it as a `Dispatch` to dodge the deeply
        // nested generic type that breaks `try_init`'s trait resolution.
        let subscriber = tracing_subscriber::registry().with(layers).with(env_filter);
        let _ = tracing::dispatcher::set_global_default(tracing::Dispatch::new(subscriber));
    }

    fn try_build_file_layer() -> Option<(BoxedLayer, tracing_appender::non_blocking::WorkerGuard)> {
        let dir = log_directory();
        std::fs::create_dir_all(&dir).ok()?;

        let appender = tracing_appender::rolling::RollingFileAppender::new(
            tracing_appender::rolling::Rotation::DAILY,
            &dir,
            "filter",
        );
        let (nb, guard) = tracing_appender::non_blocking(appender);
        let layer: BoxedLayer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(false)
            .with_writer(nb)
            .boxed();
        Some((layer, guard))
    }

    fn log_directory() -> PathBuf {
        // ProgramData is the canonical machine-wide writable location and is
        // writable by LocalService. Fall back to the literal path if the env
        // var is missing (Windows always sets it, but be defensive).
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join("PrintDog").join("filter")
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
        fn log_directory_is_under_programdata() {
            let p = log_directory();
            assert!(p.ends_with("PrintDog\\filter") || p.ends_with("PrintDog/filter"));
        }
    }
}
