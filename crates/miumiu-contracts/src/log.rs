use crate::run::ToolCallEntry;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurnEntry {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentLogs {
    pub turns: Vec<ChatTurnEntry>,
    pub tools: Vec<ToolCallEntry>,
}

pub struct DispatchOutcome<'a> {
    pub iteration: u64,
    pub status: &'a str,
    pub ttft_ms: Option<u64>,
    pub latency_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Absent when the provider omitted cache information, including errors.
    pub cached_input_tokens: Option<u64>,
    pub shadow_delta_tokens: Option<i64>,
}

/// Content-free telemetry delivered to the process-selected diagnostic sink.
pub trait DispatchTrace: Send + Sync {
    fn model_iteration(&self, outcome: DispatchOutcome<'_>);
}
pub const TRACE: nucleus_core::ServiceKey<dyn DispatchTrace> =
    nucleus_core::ServiceKey::new("miumiu/dispatch-trace");

/// Bounded views of persisted turns and tool receipts, in newest-first order.
#[async_trait::async_trait]
pub trait RunLog: Send + Sync {
    async fn recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>>;
    async fn recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>>;
}
pub const RUN_LOG: nucleus_core::ServiceKey<dyn RunLog> =
    nucleus_core::ServiceKey::new("miumiu/run-log");
