//! `ticket_json` schema v1, sent as the first variable-length field of every frame.
//!
//! Filter writes this; daemon parses, validates the minimal fields, and stores
//! the entire JSON (including unknown `extra` keys) on the resulting `Job`'s
//! metadata so future versions can introspect it without a daemon upgrade.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

/// Current schema version. Increment when adding required fields.
pub const TICKET_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintTicket {
    pub version: u32,
    pub job_uuid: String,
    #[serde(default)]
    pub job_name: Option<String>,
    #[serde(default)]
    pub document_name: Option<String>,
    #[serde(default)]
    pub source_app: Option<String>,
    #[serde(default)]
    pub page_count: Option<u32>,
    #[serde(default)]
    pub paper_size_mm: Option<[f64; 2]>,
    #[serde(default)]
    pub orientation: Option<String>,
    #[serde(default)]
    pub color_mode: Option<String>,
    #[serde(default)]
    pub duplex: Option<String>,
    #[serde(default)]
    pub copies: Option<u32>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub machine_name: Option<String>,
    #[serde(default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug)]
pub enum TicketError {
    Json(serde_json::Error),
    UnsupportedVersion(u32),
    EmptyJobUuid,
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(err) => write!(f, "ticket json invalid: {err}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported ticket version: {v}"),
            Self::EmptyJobUuid => f.write_str("ticket.job_uuid is required and must be non-empty"),
        }
    }
}

impl std::error::Error for TicketError {}

impl From<serde_json::Error> for TicketError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

fn first_non_blank(values: [Option<&str>; 2]) -> Option<String> {
    values.into_iter().find_map(|value| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

impl PrintTicket {
    pub fn parse(json: &str) -> Result<Self, TicketError> {
        let ticket: Self = serde_json::from_str(json)?;
        ticket.validate()?;
        Ok(ticket)
    }

    pub fn validate(&self) -> Result<(), TicketError> {
        if self.version != TICKET_VERSION {
            return Err(TicketError::UnsupportedVersion(self.version));
        }
        if self.job_uuid.trim().is_empty() {
            return Err(TicketError::EmptyJobUuid);
        }
        Ok(())
    }

    /// Effective job name: document metadata first, then caller job name, then `job_uuid`.
    pub fn effective_job_name(&self) -> String {
        first_non_blank([self.document_name.as_deref(), self.job_name.as_deref()])
            .unwrap_or_else(|| self.job_uuid.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_ticket() {
        let json = r#"{"version":1,"job_uuid":"f81d4fae-7dec-11d0-a765-00a0c91e6bf6"}"#;
        let ticket = PrintTicket::parse(json).unwrap();
        assert_eq!(ticket.version, 1);
        assert_eq!(ticket.job_uuid, "f81d4fae-7dec-11d0-a765-00a0c91e6bf6");
        assert!(ticket.extra.is_empty());
        assert_eq!(ticket.effective_job_name(), ticket.job_uuid);
    }

    #[test]
    fn parses_full_ticket_and_keeps_extra_keys() {
        let json = r#"{
            "version":1,
            "job_uuid":"f81d4fae-7dec-11d0-a765-00a0c91e6bf6",
            "job_name":"Invoice 042",
            "document_name":"45535064-8-1-0000621107-2-5-10.pdf",
            "source_app":"WINWORD.EXE",
            "page_count":12,
            "paper_size_mm":[210.0,297.0],
            "orientation":"portrait",
            "color_mode":"color",
            "duplex":"none",
            "copies":1,
            "user_name":"alice",
            "machine_name":"DESKTOP-1",
            "extra":{"future_key":"future_value","nested":{"k":1}}
        }"#;
        let ticket = PrintTicket::parse(json).unwrap();
        assert_eq!(ticket.job_name.as_deref(), Some("Invoice 042"));
        assert_eq!(
            ticket.document_name.as_deref(),
            Some("45535064-8-1-0000621107-2-5-10.pdf")
        );
        assert_eq!(ticket.page_count, Some(12));
        assert_eq!(ticket.paper_size_mm, Some([210.0, 297.0]));
        assert_eq!(ticket.copies, Some(1));
        assert_eq!(
            ticket.extra.get("future_key").and_then(Value::as_str),
            Some("future_value")
        );
        assert!(ticket.extra.get("nested").is_some());
        assert_eq!(
            ticket.effective_job_name(),
            "45535064-8-1-0000621107-2-5-10.pdf"
        );
    }

    #[test]
    fn falls_back_to_job_name_when_document_name_blank() {
        let json = r#"{
            "version":1,
            "job_uuid":"abc",
            "document_name":"   ",
            "job_name":"Invoice 042"
        }"#;
        let ticket = PrintTicket::parse(json).unwrap();
        assert_eq!(ticket.effective_job_name(), "Invoice 042");
    }

    #[test]
    fn rejects_unsupported_version() {
        let json = r#"{"version":2,"job_uuid":"abc"}"#;
        let err = PrintTicket::parse(json).unwrap_err();
        assert!(
            matches!(err, TicketError::UnsupportedVersion(2)),
            "got {err:?}"
        );
    }

    #[test]
    fn rejects_empty_job_uuid() {
        let json = r#"{"version":1,"job_uuid":"  "}"#;
        let err = PrintTicket::parse(json).unwrap_err();
        assert!(matches!(err, TicketError::EmptyJobUuid), "got {err:?}");
    }

    #[test]
    fn rejects_invalid_json() {
        let err = PrintTicket::parse("{not json").unwrap_err();
        assert!(matches!(err, TicketError::Json(_)), "got {err:?}");
    }

    #[test]
    fn falls_back_to_uuid_when_job_name_blank() {
        let json = r#"{"version":1,"job_uuid":"abc","job_name":"   "}"#;
        let ticket = PrintTicket::parse(json).unwrap();
        assert_eq!(ticket.effective_job_name(), "abc");
    }
}
