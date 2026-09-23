//! Runtime store: durable run ledger, pending intents, chat history persistence.
//!
//! The implementation was moved to the `plugin-store` crate (Phase 2b). This
//! module is now a re-export shim so existing `crate::runtime::store::*` paths
//! keep working unchanged. The weak back-reference to the context coordinator
//! crosses the `miumiu_storage_contracts::StoreContextLease` trait boundary.

pub use plugin_store::*;
