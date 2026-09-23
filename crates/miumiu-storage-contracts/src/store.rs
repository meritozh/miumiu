//! Store contracts: StateStore lease and RuntimeStore handle.

use async_trait::async_trait;
use nucleus_core::ServiceKey;

use miumiu_contracts::tools::{MemoryExposureContract, ToolEffectContract, ToolOutcome};
use serde::{Deserialize, Serialize};

use crate::conversation::{ConversationDisposition, ConversationTurnRecord};

/// Runtime store service: run ledger, pending intents, chat history persistence.
pub static STORE: ServiceKey<dyn RuntimeStoreService> = ServiceKey::new("miumiu/runtime-store");

#[async_trait]
pub trait RuntimeStoreService: Send + Sync {
    // Placeholder — full API migrated from src/runtime/store.rs
}

/// Lease for the MMDB StateStore. Implemented by plugin-store.
pub trait StateStoreLease: Send + Sync {
    // Placeholder
}

/// Durable tool-call receipt persisted by the store.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallEntry {
    pub tool_call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    pub effect_contract: ToolEffectContract,
    #[serde(default)]
    pub memory_exposure: MemoryExposureContract,
    pub arguments_json: Option<String>,
    pub result_json: Option<String>,
    pub status: String,
    pub outcome: Option<ToolOutcome>,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

/// Store lease that avoids RuntimeStore -> ContextCoordinator compile cycle.
/// Replaces the `Weak<ContextCoordinator>` back-reference in store.rs. The
/// store holds `Weak<dyn StoreContextLease>` and calls these async methods;
/// `ContextCoordinator` implements this trait (root crate today; plugin-context
/// later).
#[async_trait]
pub trait StoreContextLease: Send + Sync {
    /// Resolve the visible conversation turns for a session through the
    /// authoritative context window.
    async fn conversation(&self, session_id: &str) -> anyhow::Result<Vec<ConversationTurnRecord>>;
    /// Set the user-visible disposition of one durable conversation turn.
    async fn set_disposition(
        &self,
        session_id: &str,
        run_id: &str,
        disposition: ConversationDisposition,
    ) -> anyhow::Result<()>;
    /// Rebuild the LLM-facing message window for a session.
    async fn restore_window(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<miumiu_contracts::llm::ChatMessage>>;
    /// Resolve the original context projection for a persisted tool call.
    async fn tool_view(&self, call: ToolCallEntry) -> anyhow::Result<ToolCallEntry>;
    /// Record a non-chat (workflow/subagent) turn into the projection stream.
    async fn record_presentation(&self, turn: &ConversationTurnRecord) -> anyhow::Result<()>;
    /// Drop any cached per-session projection view.
    async fn clear_session_view(&self, session_id: &str) -> anyhow::Result<()>;
}
