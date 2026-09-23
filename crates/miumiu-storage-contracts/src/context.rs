//! Context storage contracts: original history database lease and projection reader.

use async_trait::async_trait;
use nucleus_core::ServiceKey;
use std::sync::Arc;

/// Context database lease: MMDB MemoryDatabase handle.
/// Trusted plugins (plugin-context owns it; plugin-feature-memory borrows it).
pub static CONTEXT_DB: ServiceKey<dyn ContextDatabaseLease> = ServiceKey::new("miumiu/context-db");

/// Context coordinator service: recovery, checkpoint, original history.
pub static CONTEXT: ServiceKey<dyn ContextService> = ServiceKey::new("miumiu/context");

#[async_trait]
pub trait ContextService: Send + Sync {
    // Placeholder — full API migrated from src/runtime/context/mod.rs
}

/// Lease for the MMDB MemoryDatabase (original history).
/// Implemented by plugin-context for mmdb::native_memory::MemoryDatabase.
pub trait ContextDatabaseLease: Send + Sync {
    /// Access the underlying MMDB native memory database.
    /// Only trusted plugins that already depend on mmdb should call this.
    fn native_db(&self) -> Arc<mmdb::native_memory::MemoryDatabase>;
}

/// History projection reader: read-only access to resolved context window.
/// Breaks the RuntimeStore -> ContextCoordinator compile cycle.
pub trait HistoryProjectionReader: Send + Sync {
    // Placeholder
}

/// Opaque handle a running tool dispatch uses to record its tool events and
/// derived sources onto the current context turn.
///
/// Breaks the plugin-tools -> plugin-context compile cycle: the tool
/// execution bridge (`MiumiuTool`) only needs to emit events and observe the
/// last provenance source. Implemented by `ContextTurn` (temporarily in the
/// root crate; moves to plugin-context in a later phase).
#[async_trait]
pub trait ToolTurnSink: Send + Sync {
    /// Persist a tool event together with its derived content sources.
    async fn emit_with_sources(
        &self,
        event: miumiu_contracts::llm::AgentEvent,
        sources: Vec<mmdb::context::RecordPin>,
    ) -> anyhow::Result<()>;

    /// The provenance pin of the last user/assistant record on the turn.
    async fn last_source(&self) -> Option<mmdb::context::RecordPin>;
}
