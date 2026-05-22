//! Per-job context: bundles everything one print job needs.
//!
//! Owns the `ResourceGuard`, the `PipeClient`, the parsed PrintTicket, and
//! a `Uuid` for correlation. Drop releases all of it (pipe closes
//! automatically via std::fs::File's Drop).

use crate::core::resource_guard::{ResourceGuard, ResourceLimits};
use crate::ticket::ParsedPrintTicket;
use uuid_lite::Uuid;

/// Stand-in for `uuid::Uuid` to avoid pulling another crate. Filter only
/// needs to MAKE one for correlation; daemon side's `printdog-wire` parses
/// the ticket which carries this as a string.
mod uuid_lite {
    /// Tiny UUID v4-ish: random 128-bit, formatted in canonical 8-4-4-4-12.
    /// We use `windows::Win32::System::Rpc::UuidCreate` so we don't add yet
    /// another crate dep.
    #[derive(Debug, Clone, Copy)]
    pub struct Uuid(pub [u8; 16]);

    impl Uuid {
        pub fn new_v4() -> Self {
            #[cfg(windows)]
            {
                use windows::Win32::System::Com::CoCreateGuid;
                // SAFETY: CoCreateGuid is documented as never failing in practice
                // on a properly initialized Windows runtime; if it does, fall back
                // to all-zeros and let the daemon reject the empty job_uuid.
                let guid = unsafe { CoCreateGuid().unwrap_or(windows::core::GUID::zeroed()) };
                let mut bytes = [0u8; 16];
                bytes[0..4].copy_from_slice(&guid.data1.to_be_bytes());
                bytes[4..6].copy_from_slice(&guid.data2.to_be_bytes());
                bytes[6..8].copy_from_slice(&guid.data3.to_be_bytes());
                bytes[8..16].copy_from_slice(&guid.data4);
                Self(bytes)
            }
            #[cfg(not(windows))]
            {
                Self([0u8; 16])
            }
        }

        /// Canonical 36-character lowercase form: xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
        pub fn hyphenated_lower(&self) -> String {
            let b = &self.0;
            format!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                b[0],
                b[1],
                b[2],
                b[3],
                b[4],
                b[5],
                b[6],
                b[7],
                b[8],
                b[9],
                b[10],
                b[11],
                b[12],
                b[13],
                b[14],
                b[15],
            )
        }
    }
}

pub struct JobContext {
    pub job_uuid: String,
    pub document_name: Option<String>,
    pub ticket: ParsedPrintTicket,
    pub guard: ResourceGuard,
}

impl JobContext {
    pub fn new(ticket: ParsedPrintTicket, limits: ResourceLimits) -> Self {
        Self::new_with_document_name(ticket, limits, None)
    }

    pub fn new_with_document_name(
        ticket: ParsedPrintTicket,
        limits: ResourceLimits,
        document_name: Option<String>,
    ) -> Self {
        Self {
            job_uuid: Uuid::new_v4().hyphenated_lower(),
            document_name,
            ticket,
            guard: ResourceGuard::new(limits),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::resource_guard::ResourceLimits;

    #[test]
    fn context_assigns_unique_uuid() {
        let a = JobContext::new(ParsedPrintTicket::default(), ResourceLimits::default());
        let b = JobContext::new(ParsedPrintTicket::default(), ResourceLimits::default());
        assert_eq!(a.job_uuid.len(), 36);
        // Both have hyphens at the canonical positions.
        for pos in [8, 13, 18, 23] {
            assert_eq!(&a.job_uuid[pos..pos + 1], "-");
        }
        // Non-Windows test stub returns all-zero UUID, so this assertion
        // is meaningful only on Windows.
        #[cfg(windows)]
        assert_ne!(a.job_uuid, b.job_uuid);
    }
}
