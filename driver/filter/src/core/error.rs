//! Filter-side error type and `HRESULT` mapping.
//!
//! Anything reachable from a COM method must convert to `HRESULT`. Anything
//! reachable from a `extern "C"` entrypoint must additionally be panic-free
//! (see `panic_guard`).

use std::fmt;

/// Filter-internal error categories. Each variant maps to a stable HRESULT so
/// we can distinguish abort modes in spooler logs and our own ETW.
#[derive(Debug)]
pub enum FilterError {
    /// Bad input from the spooler (e.g., invalid XPS, missing PrintTicket).
    BadInput(String),
    /// Resource cap exceeded (pages, RSS, decode bytes). Filter must abort
    /// the current job and emit an ABORT frame to the daemon.
    ResourceExceeded(String),
    /// Cannot reach the daemon Named Pipe (daemon down, ACL wrong, busy).
    PipeUnavailable(String),
    /// Unexpected Windows API error.
    Win32(windows::core::Error),
    /// Catch-all for `anyhow::Error` from sub-modules.
    Other(anyhow::Error),
}

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadInput(m) => write!(f, "bad input: {m}"),
            Self::ResourceExceeded(m) => write!(f, "resource cap exceeded: {m}"),
            Self::PipeUnavailable(m) => write!(f, "daemon pipe unavailable: {m}"),
            Self::Win32(e) => write!(f, "win32: {e}"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FilterError {}

impl From<anyhow::Error> for FilterError {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

impl From<std::io::Error> for FilterError {
    fn from(e: std::io::Error) -> Self {
        Self::Other(anyhow::Error::from(e))
    }
}

impl From<windows::core::Error> for FilterError {
    fn from(e: windows::core::Error) -> Self {
        Self::Win32(e)
    }
}

impl FilterError {
    /// Map to a stable HRESULT so spooler / WPP logs can distinguish abort
    /// reasons. We don't invent new FACILITY codes — we reuse standard ones
    /// so existing tooling understands them.
    pub fn to_hresult(&self) -> windows::core::HRESULT {
        use windows::Win32::Foundation::{
            E_FAIL, E_INVALIDARG, E_OUTOFMEMORY, ERROR_PIPE_NOT_CONNECTED,
        };
        use windows::core::HRESULT;

        match self {
            Self::BadInput(_) => E_INVALIDARG,
            Self::ResourceExceeded(_) => E_OUTOFMEMORY,
            // HRESULT_FROM_WIN32: 0x8007_0000 | (code & 0xFFFF). HRESULT_FROM_WIN32
            // is a C macro in winerror.h; windows-rs does not re-export it, so we
            // inline the bit pattern here. Severity = ERROR (0x8), facility = WIN32 (0x7).
            Self::PipeUnavailable(_) => {
                HRESULT((0x8007_0000u32 | (ERROR_PIPE_NOT_CONNECTED.0 & 0xFFFF)) as i32)
            }
            Self::Win32(e) => e.code(),
            Self::Other(_) => E_FAIL,
        }
    }
}

/// Convenience alias used throughout the filter.
pub type FilterResult<T> = Result<T, FilterError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_input_maps_to_invalidarg() {
        let err = FilterError::BadInput("missing job-uuid".into());
        let hr = err.to_hresult();
        assert_eq!(hr, windows::Win32::Foundation::E_INVALIDARG);
    }

    #[test]
    fn resource_exceeded_maps_to_oom() {
        let err = FilterError::ResourceExceeded("page cap".into());
        assert_eq!(err.to_hresult(), windows::Win32::Foundation::E_OUTOFMEMORY);
    }
}
