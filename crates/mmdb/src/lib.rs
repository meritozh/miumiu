//! Embedded MMDB storage for sessions, memory and settings.
//!
//! [`Store`] commits changes in one database and provides consistent
//! [`ReadView`] snapshots. [`store_format`] checks manifests and owns leases.

mod lexical;
pub mod store;
pub mod store_format;

pub use store::{CommitCursor, ReadView, SessionHit, SessionSearch, Store, StoreError};
