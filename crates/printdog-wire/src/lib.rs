//! Wire protocol v1 shared between the PrintDog daemon (`src/`) and the
//! Windows v4 Render Filter (`driver/filter/`).
//!
//! Single source of truth — both sides depend on this crate so the byte
//! layout cannot drift. Versioning the wire is versioning *this crate*.

pub mod frame;
pub mod ticket;
