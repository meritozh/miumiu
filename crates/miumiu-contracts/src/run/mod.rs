//! Durable run inputs, outcomes and the projections used during recovery.
mod input;
mod tool_receipt;
pub use input::*;
use miumiu_core::{RunContext, RunKind, RunPhase};
use serde::{Deserialize, Serialize};
pub use tool_receipt::ToolCallEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    pub fn legacy_status(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub kind: RunKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<miumiu_core::WorkBinding>,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    pub status: RunStatus,
    pub phase: RunPhase,
    pub attempt: u32,
    pub current_step_id: Option<u64>,
    pub started_at_ts: u64,
    pub updated_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub step_id: u64,
    pub phase: RunPhase,
    pub status: StepStatus,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProgressRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub epoch: u64,
    pub model_iterations: u64,
    pub compacted_messages: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub runs: usize,
    pub steps: usize,
    pub chat_turns: usize,
    pub conversation_turns: usize,
}

pub struct ToolReceiptFact {
    pub role: miumiu_core::tool::WorkToolRole,
    pub id: String,
    pub name: String,
    pub outcome: Option<miumiu_core::tool::ToolOutcome>,
    pub terminal: bool,
}

/// Session projections participate in the same runtime store as run facts.
/// The application implements the ownership checks, legacy turn projection,
/// and receipt lookup used during recovery.
#[async_trait::async_trait]
pub trait RunProjections: Send + Sync {
    /// A host-owned dispatch may outlive its local observer. Restart cleanup
    /// cannot settle it from the absence of a process-local RunGuard.
    fn preserve_unresolved_run(&self, _run: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    fn claim_chat_session(&self, id: &str) -> anyhow::Result<()>;
    fn claim_delegated_session(&self, _context: &RunContext) -> anyhow::Result<()> {
        anyhow::bail!("delegation unavailable")
    }
    fn work_session_owner(&self, id: &str) -> anyhow::Result<Option<miumiu_core::WorkId>>;
    fn tool_receipts(
        &self,
        run: &str,
        after: Option<&[u8]>,
    ) -> anyhow::Result<(Vec<ToolReceiptFact>, Option<Vec<u8>>)>;
    async fn start_chat_turn(&self, session: &str, run: &str) -> anyhow::Result<()>;
    async fn finish_chat_turn(
        &self,
        run: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()>;
    async fn interrupt_running_chat_turns(&self, error: &str) -> anyhow::Result<usize>;
    async fn interrupt_running_conversation_turns(&self, error: &str) -> anyhow::Result<usize>;
}
