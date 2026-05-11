//! `catch_unwind` helpers for FFI / COM boundary safety.
//!
//! Panic across an `extern "C"` boundary is undefined behavior. Every
//! `extern "system"` entrypoint and every COM method MUST wrap its body so a
//! Rust panic becomes a logged `E_FAIL` instead of unwinding into the
//! spooler.
//!
//! Architecture invariant 3: "all `extern "C"` boundaries use panic_guard".

use std::panic::{AssertUnwindSafe, catch_unwind};
use windows::Win32::Foundation::E_FAIL;
use windows::core::HRESULT;

/// Run `body` and convert any panic into `E_FAIL`. Safe to call from
/// `extern "system"` and COM methods.
pub fn guard_hresult<F>(body: F) -> HRESULT
where
    F: FnOnce() -> HRESULT,
{
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(hr) => hr,
        Err(payload) => {
            log_panic_payload(&payload);
            E_FAIL
        }
    }
}

/// Same as `guard_hresult` but for COM methods returning `Result<T, ...>`.
/// Returns `Err(E_FAIL)` on panic.
pub fn guard_result<T, F>(body: F) -> windows::core::Result<T>
where
    F: FnOnce() -> windows::core::Result<T>,
{
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(v) => v,
        Err(payload) => {
            log_panic_payload(&payload);
            Err(windows::core::Error::from(E_FAIL))
        }
    }
}

fn log_panic_payload(payload: &Box<dyn std::any::Any + Send>) {
    let msg = if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    };
    // Filter runs as LocalService — stdout/stderr go nowhere. tracing-subscriber
    // is wired to OutputDebugString in lib.rs init.
    tracing::error!(panic_message = %msg, "filter panic caught at FFI boundary");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_returns_inner_hresult_on_success() {
        let hr = guard_hresult(|| windows::Win32::Foundation::S_OK);
        assert_eq!(hr, windows::Win32::Foundation::S_OK);
    }

    #[test]
    fn guard_converts_panic_to_efail() {
        let hr = guard_hresult(|| {
            panic!("boom");
        });
        assert_eq!(hr, E_FAIL);
    }

    #[test]
    fn guard_converts_string_panic_to_efail() {
        let hr = guard_hresult(|| {
            panic!("dynamic string {}", 42);
        });
        assert_eq!(hr, E_FAIL);
    }
}
