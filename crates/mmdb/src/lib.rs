//! # mmdb — embedded context, memory, and state store
//!
//! `mmdb` provides:
//! - [`Store`]: single-database session storage and consistent snapshots.
//! - [`StateStore`]: namespaced JSON key-value store with optimistic CAS and multi-namespace batches.
//! - [`context`]: durable conversation history, checkpoints, session state, and memories.
//! - [`store_format`]: managed-store format verification and exclusive leases.

pub mod core;
pub mod context;
mod database;
mod lexical;
mod record;
mod record_table;
mod search_index;

pub use database::{Database, DatabaseError, DATABASE_FORMAT_ID};
pub use record::{Actor, EraId, OperationId, RecordState, Scope, TemporalFacts};

const MAX_SCOPES: usize = 32;
mod state;
pub mod store;
pub mod store_format;

pub use state::{NamespacedStateMutation, StateEntry, StateMutation, StatePage, StateStore};
pub use store::{CommitCursor, ReadView, Store, StoreError};
pub use store_format::StoreFormatDescriptor;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
