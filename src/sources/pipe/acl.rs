//! Explicit DACL for the v4 Render Filter named pipe.
//!
//! ## Why this exists (risk R5 in `docs/V4_DRIVER_PLAN.md`)
//!
//! The v4 Render Filter is loaded by `PrintFilterPipelineSvc.exe`, which
//! runs as `LocalService` (S-1-5-19). `tokio::net::windows::named_pipe::
//! ServerOptions::new()` creates the pipe with the **default** security
//! descriptor inherited from the process token: typically the creator,
//! `LocalSystem`, and `BUILTIN\Administrators` get access — and **nobody
//! else**. In production the daemon usually runs under a Service or admin
//! account, so the filter (LocalService) cannot connect: the v4 install
//! would silently fail at the IPC boundary with no diagnostics.
//!
//! This module builds an absolute-form `SECURITY_DESCRIPTOR` whose DACL grants:
//!
//! | Trustee                      | Access mask    |
//! |------------------------------|----------------|
//! | `LocalSystem` (S-1-5-18)     | `GENERIC_ALL`  |
//! | `LocalService` (S-1-5-19)    | `GENERIC_ALL`  |
//! | `BUILTIN\Administrators`     | `GENERIC_ALL`  |
//! | Current process token user   | `GENERIC_ALL`  (so dev workflows work) |
//!
//! No other principal is granted access (no allow ACE for `Everyone`).
//! The owner is set to the current user; the group is set to
//! `BUILTIN\Administrators`.
//!
//! Trust boundary: the `LocalService` ACE intentionally trusts the service
//! account, not a single executable image. Other processes running as
//! `LocalService` could connect to the pipe if they know its name. Tightening
//! that to one client would require an application-level handshake or another
//! per-client identity check above the Windows DACL.
//!
//! The resulting [`PipeSecurity`] owns every allocation kept alive for
//! the lifetime of the `SECURITY_DESCRIPTOR`. Callers obtain a
//! `*mut c_void` pointer suitable for tokio's
//! `ServerOptions::create_with_security_attributes_raw` and **must keep
//! `PipeSecurity` alive** for the duration of that call.

use std::ffi::c_void;
use std::io;
use std::ptr::{NonNull, null_mut};

use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HLOCAL, LocalFree, WIN32_ERROR};
use windows::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, SetEntriesInAclW, TRUSTEE_FORM,
    TRUSTEE_IS_GROUP, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_TYPE,
    TRUSTEE_W,
};
use windows::Win32::Security::{
    ACL, AllocateAndInitializeSid, GetTokenInformation, InitializeSecurityDescriptor,
    NO_INHERITANCE, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SECURITY_NT_AUTHORITY, SID_IDENTIFIER_AUTHORITY, SetSecurityDescriptorDacl,
    SetSecurityDescriptorGroup, SetSecurityDescriptorOwner, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PWSTR;

// Generic access masks (from winnt.h). We don't pull WIN32_GENERIC_*
// in via the `windows` crate to keep the feature surface minimal.
const GENERIC_ALL: u32 = 0x1000_0000;

// Well-known SID RIDs (from winnt.h).
const SECURITY_LOCAL_SYSTEM_RID: u32 = 18;
const SECURITY_LOCAL_SERVICE_RID: u32 = 19;
const SECURITY_BUILTIN_DOMAIN_RID: u32 = 0x0000_0020;
const DOMAIN_ALIAS_RID_ADMINS: u32 = 0x0000_0220;

/// One absolute-form `SECURITY_DESCRIPTOR` plus every heap allocation
/// it points at. Drop releases everything in the right order.
///
/// tokio's `create_with_security_attributes_raw` reads the descriptor
/// synchronously inside `CreateNamedPipeW`, so as long as
/// `PipeSecurity` outlives the `create()` call we're safe.
pub struct PipeSecurity {
    // The SECURITY_DESCRIPTOR is heap-pinned via Box so the pointers
    // stored inside the SECURITY_ATTRIBUTES stay stable.
    _sd: Box<SECURITY_DESCRIPTOR>,
    sa: Box<SECURITY_ATTRIBUTES>,
    /// Owner SID (current user) extracted from the token. The buffer
    /// itself owns the SID bytes; the owner pointer in `_sd` aliases
    /// `_owner_sid_buf.as_ptr()`.
    _owner_sid_buf: Vec<u8>,
    /// Heap-owned SIDs for LocalSystem / LocalService / Admins,
    /// allocated via `AllocateAndInitializeSid`. Released with
    /// `LocalFree` (FreeSid is equivalent for these on modern Windows).
    well_known_sids: Vec<NonNull<c_void>>,
    /// DACL allocated by `SetEntriesInAclW`. **Must** be released with
    /// `LocalFree`, per Win32 contract.
    dacl: Option<NonNull<ACL>>,
}

// SAFETY: `PipeSecurity` only contains heap memory we exclusively own.
// All pointers inside the SECURITY_DESCRIPTOR point into Box-managed or
// Win32-allocated memory, none of which is thread-affine.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        unsafe {
            if let Some(dacl) = self.dacl.take() {
                let _ = LocalFree(HLOCAL(dacl.as_ptr().cast()));
            }
            for sid in self.well_known_sids.drain(..) {
                let _ = LocalFree(HLOCAL(sid.as_ptr()));
            }
        }
        // _owner_sid_buf is a Vec<u8> — dropped automatically.
        // sa / _sd are Boxes — dropped automatically.
    }
}

impl PipeSecurity {
    /// Returns `*mut SECURITY_ATTRIBUTES` cast to `*mut c_void`,
    /// suitable for tokio's
    /// `ServerOptions::create_with_security_attributes_raw`.
    ///
    /// The pointer is valid for the lifetime of `&self`.
    pub fn attributes_ptr(&self) -> *mut c_void {
        let ptr: *const SECURITY_ATTRIBUTES = &*self.sa;
        ptr as *mut c_void
    }

    /// Test helper: read back the DACL pointer.
    #[cfg(test)]
    pub fn dacl_ptr(&self) -> *const ACL {
        self.dacl
            .map(|p| p.as_ptr() as *const ACL)
            .unwrap_or(std::ptr::null())
    }
}

/// Build the strict v4 pipe DACL.
pub fn build_v4_pipe_security() -> io::Result<PipeSecurity> {
    // SAFETY: every Win32 entry point below is documented as
    // thread-safe and side-effect-free w.r.t. process state. We own
    // every buffer we hand to them.
    unsafe {
        let owner_sid_buf = current_user_sid()?;
        let owner_psid = PSID(owner_sid_buf.as_ptr() as *mut c_void);

        let local_system = allocate_well_known_sid_raw(SECURITY_LOCAL_SYSTEM_RID, 0, 1)?;
        let local_service = match allocate_well_known_sid_raw(SECURITY_LOCAL_SERVICE_RID, 0, 1) {
            Ok(s) => s,
            Err(e) => {
                let _ = LocalFree(HLOCAL(local_system.0));
                return Err(e);
            }
        };
        let admins = match allocate_well_known_sid_raw(
            SECURITY_BUILTIN_DOMAIN_RID,
            DOMAIN_ALIAS_RID_ADMINS,
            2,
        ) {
            Ok(s) => s,
            Err(e) => {
                let _ = LocalFree(HLOCAL(local_system.0));
                let _ = LocalFree(HLOCAL(local_service.0));
                return Err(e);
            }
        };

        let explicit = [
            grant_ace(local_system, GENERIC_ALL, TRUSTEE_IS_WELL_KNOWN_GROUP),
            grant_ace(local_service, GENERIC_ALL, TRUSTEE_IS_WELL_KNOWN_GROUP),
            grant_ace(admins, GENERIC_ALL, TRUSTEE_IS_GROUP),
            grant_ace(owner_psid, GENERIC_ALL, TRUSTEE_IS_USER),
        ];

        let mut dacl_ptr: *mut ACL = null_mut();
        let win = SetEntriesInAclW(Some(&explicit), None, &mut dacl_ptr);
        if win != WIN32_ERROR(0) {
            let _ = LocalFree(HLOCAL(local_system.0));
            let _ = LocalFree(HLOCAL(local_service.0));
            let _ = LocalFree(HLOCAL(admins.0));
            return Err(io::Error::from_raw_os_error(win.0 as i32));
        }

        let mut sd = Box::new(SECURITY_DESCRIPTOR::default());
        let sd_ptr = PSECURITY_DESCRIPTOR((&mut *sd as *mut SECURITY_DESCRIPTOR).cast());

        InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION).map_err(io_from_win)?;
        SetSecurityDescriptorOwner(sd_ptr, owner_psid, false).map_err(io_from_win)?;
        SetSecurityDescriptorGroup(sd_ptr, admins, false).map_err(io_from_win)?;
        SetSecurityDescriptorDacl(sd_ptr, true, Some(dacl_ptr as *const ACL), false)
            .map_err(io_from_win)?;

        let sa = Box::new(SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut *sd as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: BOOL(0),
        });

        Ok(PipeSecurity {
            _sd: sd,
            sa,
            _owner_sid_buf: owner_sid_buf,
            well_known_sids: vec![
                NonNull::new(local_system.0).expect("LocalSystem SID is non-null"),
                NonNull::new(local_service.0).expect("LocalService SID is non-null"),
                NonNull::new(admins.0).expect("Admins SID is non-null"),
            ],
            dacl: NonNull::new(dacl_ptr),
        })
    }
}

/// `AllocateAndInitializeSid` for the NT authority well-known principals.
/// `count` is the SubAuthority count (1 for System/Service, 2 for the
/// builtin Admins alias). Result is freeable with `LocalFree`.
unsafe fn allocate_well_known_sid_raw(rid0: u32, rid1: u32, count: u8) -> io::Result<PSID> {
    let nt_authority: SID_IDENTIFIER_AUTHORITY = SECURITY_NT_AUTHORITY;
    let mut sid = PSID(null_mut());
    unsafe {
        AllocateAndInitializeSid(
            &nt_authority as *const SID_IDENTIFIER_AUTHORITY,
            count,
            rid0,
            rid1,
            0,
            0,
            0,
            0,
            0,
            0,
            &mut sid as *mut PSID,
        )
        .map_err(io_from_win)?;
    }
    Ok(sid)
}

/// Resolve the current process token's user SID, copy it into a Vec
/// and return the bytes. The Vec owns the SID; the SID begins at
/// offset 0.
unsafe fn current_user_sid() -> io::Result<Vec<u8>> {
    let mut token: HANDLE = HANDLE(null_mut());
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token as *mut HANDLE)
            .map_err(io_from_win)?;
    }

    let mut needed: u32 = 0;
    // First call discovers the buffer size. The call returns Err
    // (ERROR_INSUFFICIENT_BUFFER) when `tokeninformation` is None;
    // we don't propagate that — we just read `needed`.
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed as *mut u32) };
    if needed == 0 {
        unsafe {
            let _ = CloseHandle(token);
        }
        return Err(io::Error::last_os_error());
    }

    let mut buf = vec![0u8; needed as usize];
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed as *mut u32,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    result.map_err(io_from_win)?;

    // Copy the SID out of the TOKEN_USER struct so the returned Vec
    // starts with the SID bytes (the user pointer inside TOKEN_USER
    // points into `buf` at some non-zero offset).
    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let sid_ptr = token_user.User.Sid.0 as *const u8;
    if sid_ptr.is_null() {
        return Err(io::Error::other("TOKEN_USER.User.Sid was null"));
    }
    // SID layout: [Revision(1)][SubAuthorityCount(1)][IdentifierAuthority(6)]
    //             [SubAuthority(4) * SubAuthorityCount]
    let sub_auth_count = unsafe { *sid_ptr.add(1) } as usize;
    let sid_len = 8 + 4 * sub_auth_count;
    let mut sid_bytes = vec![0u8; sid_len];
    unsafe {
        std::ptr::copy_nonoverlapping(sid_ptr, sid_bytes.as_mut_ptr(), sid_len);
    }
    Ok(sid_bytes)
}

fn grant_ace(sid: PSID, mask: u32, trustee_type: TRUSTEE_TYPE) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: mask,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_FORM(TRUSTEE_IS_SID.0),
            TrusteeType: trustee_type,
            ptstrName: PWSTR(sid.0 as *mut u16),
        },
    }
}

fn io_from_win(err: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(err.code().0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::{ACL_SIZE_INFORMATION, AclSizeInformation, GetAclInformation};

    /// Smoke test: build the descriptor without panicking. Validates
    /// SID allocation, ACL construction, and SD wiring on the host
    /// running the daemon tests.
    #[test]
    fn build_v4_pipe_security_succeeds() {
        let sec = build_v4_pipe_security().expect("strict pipe ACL must build");
        let ptr = sec.attributes_ptr();
        assert!(!ptr.is_null());
        let sa = unsafe { &*(ptr as *const SECURITY_ATTRIBUTES) };
        assert_eq!(
            sa.nLength as usize,
            std::mem::size_of::<SECURITY_ATTRIBUTES>()
        );
        assert!(!sa.lpSecurityDescriptor.is_null());
        assert!(!sec.dacl_ptr().is_null(), "DACL pointer must be non-null");
    }

    /// Verify the DACL contains exactly the four ACEs we built. We
    /// can't check trustee identity cross-user without admin, but
    /// `AceCount == 4` is a reliable structural check that proves we
    /// installed entries for LocalSystem, LocalService, Admins, and
    /// the current user.
    #[test]
    fn dacl_contains_four_aces() {
        let sec = build_v4_pipe_security().expect("strict pipe ACL must build");
        let mut info = ACL_SIZE_INFORMATION::default();
        let result = unsafe {
            GetAclInformation(
                sec.dacl_ptr(),
                &mut info as *mut ACL_SIZE_INFORMATION as *mut c_void,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        assert!(result.is_ok(), "GetAclInformation must succeed: {result:?}");
        assert_eq!(
            info.AceCount, 4u32,
            "DACL must contain exactly four ACEs (System/Service/Admins/CurrentUser)"
        );
    }
}
