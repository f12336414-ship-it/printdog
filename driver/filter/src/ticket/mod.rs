//! PrintTicket XML parsing.
//!
//! v4 print drivers receive a PrintTicket XML blob describing the user's
//! intent (paper size, orientation, copies, color, duplex). We only extract
//! the minimum needed to populate the daemon-side ticket JSON; everything
//! else is preserved in `extra` for future versions.

pub mod parser;

pub use parser::{ParsedPrintTicket, parse_minimal};
