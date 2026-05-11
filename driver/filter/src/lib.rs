//! PrintDog v4 Render Filter — DLL entry points.
//!
//! Loaded by `PrintFilterPipelineSvc.exe` per print job. Implements
//! `IPrintPipelineFilter` and exports the standard COM in-proc surface
//! (`DllGetClassObject`, `DllCanUnloadNow`, `DllMain`).
//!
//! See `docs/V4_DRIVER_ARCHITECTURE.md` §4 for the design.

#![cfg_attr(not(windows), allow(dead_code))]
#![forbid(unsafe_op_in_unsafe_fn)]

#[cfg(not(windows))]
compile_error!(
    "printdog-filter is Windows-only (loaded by PrintFilterPipelineSvc). \
     Build it on Windows with `cargo build -p printdog-filter`."
);

pub mod core;
pub mod filter;
pub mod ipc;
pub mod job_context;
pub mod pdf;
pub mod ticket;
pub mod xps;

#[cfg(windows)]
pub mod com_filter;

#[cfg(windows)]
pub use lib_state::{ACTIVE_INSTANCE_COUNT, CLSID_PRINTDOG_FILTER};

/// Constants and counters that need to live outside the per-DLL-entrypoint
/// module so `com_filter` can also reach them. Same module visibility, just
/// no name mangling on the FFI exports.
#[cfg(windows)]
pub mod lib_state {
    use windows::core::GUID;

    /// Filter CLSID. Referenced by `driver/inf/PrintDogManifest.xml`. Once
    /// shipped, this MUST NOT change — installed driver packages bind to it.
    pub const CLSID_PRINTDOG_FILTER: GUID = GUID::from_u128(0xB9B9C5D3_7E2A_4F1D_8C6B_2A1D8E3F4C5B);

    /// Counts active class-factory + filter instances. The spooler calls
    /// `DllCanUnloadNow` periodically; we must report S_FALSE while any
    /// instance is alive.
    pub static ACTIVE_INSTANCE_COUNT: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::{BOOL, HMODULE, S_FALSE, S_OK};
    use windows::core::{GUID, HRESULT};

    /// `DllMain` is intentionally minimal — no per-process init beyond what
    /// the loader does for us. Avoid touching COM, files, or threads here.
    #[unsafe(no_mangle)]
    pub extern "system" fn DllMain(
        _module: HMODULE,
        _reason: u32,
        _reserved: *mut core::ffi::c_void,
    ) -> BOOL {
        BOOL::from(true)
    }

    /// Standard COM in-proc entry. Delegates to `com_filter::dll_get_class_object`
    /// which builds the ClassFactory, validates CLSID, and writes the
    /// QueryInterface result into `ppv`.
    ///
    /// # Safety
    /// `rclsid`, `riid`, `ppv` must be valid pointers per the COM contract.
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut core::ffi::c_void,
    ) -> HRESULT {
        if rclsid.is_null() || riid.is_null() {
            return windows::Win32::Foundation::E_POINTER;
        }
        // SAFETY: COM contract requires rclsid / riid to be valid pointers.
        let rclsid_ref = unsafe { &*rclsid };
        let riid_ref = unsafe { &*riid };
        super::com_filter::dll_get_class_object(rclsid_ref, riid_ref, ppv)
    }

    /// Spooler polls this; we are unloadable iff there are no live filter
    /// instances or class factories.
    #[unsafe(no_mangle)]
    pub extern "system" fn DllCanUnloadNow() -> HRESULT {
        if super::lib_state::ACTIVE_INSTANCE_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lib_loads_without_panic() {
        // Lightweight sanity test that the crate compiles and constants are
        // defined. Real COM behavior is exercised end-to-end by the install
        // + Notepad-print smoke test in P1-E4.
        #[cfg(windows)]
        {
            assert_eq!(
                format!("{:X}", super::CLSID_PRINTDOG_FILTER.data1),
                "B9B9C5D3"
            );
        }
    }
}
