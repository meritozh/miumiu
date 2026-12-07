//! # mmdb — embedded context, evidence memory, and state store
//!
//! `mmdb` provides:
//! - [`StateStore`]: namespaced JSON key-value store with optimistic CAS and multi-namespace batches.
//! - [`native_memory`] & [`context`]: evidence-backed semantic memory and durable conversation context.
//! - [`store_format`]: managed-store format verification, exclusive leases, and recoverable reset.

pub mod core;
pub mod native_memory;
pub use native_memory::context;
mod state;
pub mod store_format;

pub use state::{NamespacedStateMutation, StateEntry, StateMutation, StatePage, StateStore};
pub use store_format::StoreFormatDescriptor;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
