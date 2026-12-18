//! Durable conversation context.
//!
//! Open a fresh context format with [`Database::create`], then
//! obtain an owner-scoped handle with [`Database::context`]. The handle
//! shares the database lease, write lock and synchronous batch commit.

mod checkpoints;
mod history;
mod memories;
mod records;
pub(crate) mod search;
mod sessions;
pub(crate) mod storage;
mod types;

#[cfg(test)]
mod tests;

pub use types::*;

use crate::database::{self, open_partition, Storage};
use crate::{Database, DatabaseError, OperationId};
use fjall::{Keyspace, PartitionHandle};

pub const PAYLOAD_CHUNK_BYTES: usize = 32 * 1024;
pub const MAX_PAYLOAD_PAGE_BYTES: usize = 1024 * 1024;
pub const MAX_RECORD_BYTES: usize = 128 * 1024;
pub const MAX_CONTEXT_NAME_BYTES: usize = 256;
pub const MAX_CONTEXT_SOURCES: usize = 64;
/// The most records one [`ContextStore::sweep_session`] call deletes payloads of.
pub const MAX_SWEEP_RECORDS: usize = 1024;
pub const MAX_MEMORY_TEXT_BYTES: usize = 1024;
pub const MAX_MEMORY_SOURCES: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum ContextError {
    #[error("{0}")]
    Database(#[from] DatabaseError),
    #[error("context input I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("context serialization: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("invalid context input: {0}")]
    InvalidInput(String),
    #[error("corrupt context: {0}")]
    Corrupt(String),
    #[error("context reference is outside the allowed owner or scope")]
    AccessDenied,
    #[error("context record not found: {}", .0.id)]
    NotFound(ContextRef),
    #[error("context record or its source is unavailable: {}", .0.id)]
    Unavailable(ContextRef),
    #[error("context record's session has expired and its content is gone: {}", .0.id)]
    Expired(ContextRef),
    #[error("session {session} is {state} and takes no new records")]
    SessionInactive { session: String, state: SessionState },
    #[error("session {} has an open turn of run {}", .0.session, .0.run)]
    TurnStillOpen(OpenTurn),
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
    #[error("conversation turn rule: {0}")]
    Turn(TurnViolation),
    #[error("context commit outcome unknown for operation {0}; inspect its receipt or retry the same operation")]
    CommitUnknown(OperationId),
    #[error("context validation or query budget exceeded")]
    BudgetExceeded,
}

/// Why a history record does not fit the session's conversation turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TurnViolation {
    #[error("the record continues or closes a turn that is not open")]
    NoOpenTurn,
    #[error("the run already has an open turn in this session")]
    AlreadyOpen,
    #[error("the run's turn in this session has already closed")]
    AlreadyClosed,
}

impl From<fjall::Error> for ContextError {
    fn from(e: fjall::Error) -> Self {
        Self::Database(DatabaseError::Storage(e.to_string()))
    }
}

pub type ContextResult<T> = Result<T, ContextError>;

pub(crate) struct ContextPartitions {
    pub(crate) adjacency: PartitionHandle,
    pub(crate) meta: PartitionHandle,
    #[cfg(test)]
    pub(crate) fail_commit_ack: std::sync::atomic::AtomicBool,
}

impl ContextPartitions {
    pub(crate) fn open(keyspace: &Keyspace) -> database::Result<Self> {
        let p = |name| open_partition(keyspace, name);
        Ok(Self {
            adjacency: p("context_adjacency_v1")?,
            meta: p("context_meta_v1")?,
            #[cfg(test)]
            fail_commit_ack: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

pub struct ContextStore<'a> {
    pub(crate) db: &'a Storage,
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

impl Database {
    pub fn context(&self, access: ContextAccess) -> ContextResult<ContextStore<'_>> {
        ContextStore::new(&self.storage, access)
    }
}

impl<'a> ContextStore<'a> {
    pub(crate) fn new(db: &'a Storage, access: ContextAccess) -> ContextResult<Self> {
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
        if access.scopes.is_empty() || access.scopes.len() > crate::MAX_SCOPES {
            return Err(ContextError::InvalidInput(
                "provide 1..=32 allowed scopes".into(),
            ));
        }
        Ok(ContextStore {
            db,
            parts: &db.context,
            access,
        })
    }
}
