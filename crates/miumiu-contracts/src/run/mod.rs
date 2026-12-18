//! Durable run inputs, outcomes and the projections used during recovery.
mod input;
mod tool_receipt;
pub use input::*;
use miumiu_core::{RunKind, RunPhase};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<miumiu_core::TopicId>,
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

impl RunRecord {
    /// The run's identity as its writers saw it, at its first step.
    pub fn context(&self) -> miumiu_core::RunContext {
        miumiu_core::RunContext {
            run_id: self.run_id.clone(),
            session_id: self.session_id.clone(),
            topic_id: self.topic_id,
            parent_run_id: self.parent_run_id.clone(),
            step_id: 0,
            profile_id: self.profile_id.clone(),
            profile_revision: self.profile_revision,
            feature_digest: self.feature_digest.clone(),
            attempt: self.attempt,
            kind: self.kind,
            work: self.work,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub step_id: u64,
    pub phase: RunPhase,
    pub status: RunStatus,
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
    pub conversation_turns: usize,
}

pub struct ToolReceiptFact {
    pub role: miumiu_core::tool::WorkToolRole,
    pub id: String,
    pub name: String,
    pub outcome: Option<miumiu_core::tool::ToolOutcome>,
    pub terminal: bool,
}
