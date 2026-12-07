//! Harness-independent context on the native memory transaction kernel.
//!
//! Open a fresh context format with [`MemoryDatabase::create_context`], then
//! obtain an owner-scoped handle with [`MemoryDatabase::context`]. The handle
//! shares the native lease, write lock, keyspace and synchronous batch commit.

mod actions;
mod catalog;
mod checkpoints;
mod history;
mod records;
mod search;
pub(crate) mod storage;
mod types;

#[cfg(test)]
mod tests;

pub use types::*;

use super::{MemoryDatabase, MemoryError, MemoryResult, OperationId};
use fjall::{Keyspace, PartitionHandle};

pub const CONTEXT_STORE_FORMAT_ID: &str = "mmdb-context-v1";
pub const PAYLOAD_CHUNK_BYTES: usize = 32 * 1024;
pub const MAX_PAYLOAD_PAGE_BYTES: usize = 1024 * 1024;
pub const MAX_RECORD_BYTES: usize = 128 * 1024;
pub const MAX_CONTEXT_NAME_BYTES: usize = 256;
pub const MAX_CONTEXT_SOURCES: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("{0}")]
    Native(#[from] MemoryError),
    #[error("context input I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("context serialization: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("invalid context input: {0}")]
    InvalidInput(String),
    #[error("corrupt context: {0}")]
    Corrupt(String),
    #[error("context operations require a fresh {CONTEXT_STORE_FORMAT_ID} store; reset rather than migrate legacy data")]
    UnsupportedFormat,
    #[error("context reference is outside the allowed owner or scope")]
    AccessDenied,
    #[error("context record not found: {}", .0.id)]
    NotFound(ContextRef),
    #[error("context record or its source is unavailable: {}", .0.id)]
    Unavailable(ContextRef),
    #[error("context revision conflict: expected {expected}, actual {actual}")]
    RevisionConflict { expected: u64, actual: u64 },
    #[error("context availability conflict: expected {expected}, actual {actual}")]
    AvailabilityConflict { expected: u64, actual: u64 },
    #[error("history position conflict: expected {expected}, actual {actual}")]
    HistoryConflict { expected: u64, actual: u64 },
    #[error("context type already has a different definition: {0}")]
    TypeConflict(String),
    #[error("operation or event identity was reused with different content")]
    IdempotencyConflict,
    #[error("context commit outcome unknown for operation {0}; inspect its receipt or retry the same operation")]
    CommitUnknown(OperationId),
    #[error("context validation or query budget exceeded")]
    BudgetExceeded,
}

impl From<fjall::Error> for ContextError {
    fn from(e: fjall::Error) -> Self {
        Self::Native(super::storage_error(e))
    }
}

pub type ContextResult<T> = Result<T, ContextError>;

pub(crate) struct ContextPartitions {
    pub(crate) headers: PartitionHandle,
    pub(crate) heads: PartitionHandle,
    pub(crate) payloads: PartitionHandle,
    pub(crate) names: PartitionHandle,
    pub(crate) action_names: PartitionHandle,
    pub(crate) operations: PartitionHandle,
    pub(crate) history_order: PartitionHandle,
    pub(crate) history_heads: PartitionHandle,
    pub(crate) events: PartitionHandle,
    pub(crate) calls: PartitionHandle,
    pub(crate) results: PartitionHandle,
    pub(crate) postings: PartitionHandle,
    pub(crate) record_terms: PartitionHandle,
    pub(crate) adjacency: PartitionHandle,
    pub(crate) messages: PartitionHandle,
    pub(crate) checkpoints: PartitionHandle,
    pub(crate) lifecycle: PartitionHandle,
    #[cfg(test)]
    pub(crate) fail_commit_ack: std::sync::atomic::AtomicBool,
}

impl ContextPartitions {
    pub(super) fn open(keyspace: &Keyspace) -> MemoryResult<Self> {
        let p = |name| super::open_partition(keyspace, name);
        Ok(Self {
            headers: p("context_headers_v1")?,
            heads: p("context_heads_v1")?,
            payloads: p("context_payloads_v1")?,
            names: p("context_type_names_v1")?,
            action_names: p("context_action_names_v1")?,
            operations: p("context_operations_v1")?,
            history_order: p("context_history_order_v1")?,
            history_heads: p("context_history_heads_v1")?,
            events: p("context_history_events_v1")?,
            calls: p("context_tool_calls_v1")?,
            results: p("context_tool_results_v1")?,
            postings: p("context_postings_v1")?,
            record_terms: p("context_record_terms_v1")?,
            adjacency: p("context_adjacency_v1")?,
            messages: p("context_messages_v1")?,
            checkpoints: p("context_checkpoints_v1")?,
            lifecycle: p("context_lifecycle_v1")?,
            #[cfg(test)]
            fail_commit_ack: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

pub struct ContextStore<'a> {
    pub(crate) db: &'a MemoryDatabase,
    pub(crate) parts: &'a ContextPartitions,
    pub(crate) access: ContextAccess,
}

/// Keeps validated source heads and availability stable until dropped.
///
/// This guard holds the context database's write lock. Only perform bounded,
/// synchronous work while holding it; do not call back into this database,
/// await, or run external effects. When coordinating with a separate state
/// store, always acquire this guard before that store's write lock.
#[must_use = "source validity is protected only while the guard is held"]
pub struct CurrentSourcesGuard<'a> {
    _lock: parking_lot::MutexGuard<'a, ()>,
    availability_epoch: u64,
}

impl CurrentSourcesGuard<'_> {
    pub fn availability_epoch(&self) -> u64 {
        self.availability_epoch
    }
}

impl MemoryDatabase {
    pub fn context(&self, access: ContextAccess) -> ContextResult<ContextStore<'_>> {
        storage::validate_name(&access.owner, "owner")?;
        for value in [
            &access.agent,
            &access.session,
            &access.run,
            &access.parent_run,
        ]
        .into_iter()
        .flatten()
        {
            storage::validate_name(value, "provenance identity")?;
        }
        if access.parent_run.is_some() && (access.run.is_none() || access.parent_run == access.run)
        {
            return Err(ContextError::InvalidInput(
                "a child run requires a distinct parent identity".into(),
            ));
        }
        if access.scopes.is_empty() || access.scopes.len() > super::MAX_RECALL_SCOPES {
            return Err(ContextError::InvalidInput(
                "provide 1..=32 allowed scopes".into(),
            ));
        }
        Ok(ContextStore {
            db: self,
            parts: self
                .context
                .as_ref()
                .ok_or(ContextError::UnsupportedFormat)?,
            access,
        })
    }
}
