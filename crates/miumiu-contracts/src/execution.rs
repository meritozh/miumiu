//! Live admission authority shared by model and tool dispatch.
use crate::llm::TokenUsage;
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExecutionStop {
    #[error("work execution stopped or authorization changed")]
    Revoked,
    #[error("execution report was durably submitted")]
    Reported,
    #[error("work budget exhausted")]
    Budget,
    #[error("work usage requires reconciliation")]
    UsageUncertain,
    #[error("work source is unavailable")]
    SourceUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCallKind {
    Task,
    Checkpoint,
    GraphNode,
    Planner,
    Delegate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCall {
    pub id: String,
    pub run_id: String,
    pub kind: ModelCallKind,
    pub estimated_input_tokens: u64,
    pub max_output_tokens: u64,
}

/// Implementations own admission ordering, durable reservations and settlement.
/// Returning from admission marks an action in flight; no lock spans its I/O.
#[async_trait::async_trait]
pub trait ExecutionAuthority: Send + Sync {
    fn stopped(&self) -> Option<ExecutionStop>;
    /// How much longer the execution may stay active before its budget stops
    /// it; none when no budget limits its active time. The clock runs while
    /// it waits.
    fn active_left(&self) -> Option<std::time::Duration>;
    async fn admit_model(&self, call: ModelCall) -> anyhow::Result<()>;
    async fn settle_model(&self, id: &str, usage: Option<TokenUsage>) -> anyhow::Result<()>;
    /// Withdraws an admitted model call that was never sent.
    async fn release_model(&self, id: &str) -> anyhow::Result<()>;
    async fn admit_tool(&self) -> anyhow::Result<()>;
    async fn inputs_delivered(&self, history: RecordPin) -> anyhow::Result<()>;
    async fn finish_active(&self, elapsed_ms: u64) -> anyhow::Result<()>;
}
