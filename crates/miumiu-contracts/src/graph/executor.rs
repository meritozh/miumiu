use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::model::GraphNode;

#[derive(Debug, Clone)]
pub struct NodeExecutionRequest {
    pub execution_id: String,
    pub run_id: String,
    /// The run whose conversation turn this graph's history continues
    /// ([`super::model::GraphRun::invoking_run_id`]).
    pub invoking_run_id: Option<String>,
    pub session_id: String,
    pub topic_id: Option<miumiu_core::TopicId>,
    pub plan_revision: u32,
    pub tool_snapshot_digest: String,
    pub node: GraphNode,
    pub input: Value,
    pub attempt: u32,
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeExecutionOutput {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_sources: Vec<mmdb::context::RecordPin>,
    #[serde(default)]
    pub output: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_receipt_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeExecutionFailure {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    /// True when dispatch crossed the executor's effect boundary, even if an
    /// idempotency key still makes another attempt safe.
    pub effect_may_have_started: bool,
    /// True when the executor cannot prove whether an external effect happened.
    pub effect_unknown: bool,
}

impl NodeExecutionFailure {
    fn new(code: impl Into<String>, message: impl Into<String>, retryable: bool, effect_may_have_started: bool, effect_unknown: bool) -> Self {
        Self { code: code.into(), message: message.into(), retryable, effect_may_have_started, effect_unknown }
    }
    pub fn permanent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message, false, false, false)
    }
    pub fn transient(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message, true, true, false)
    }
    pub fn post_dispatch_permanent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message, false, true, false)
    }
    pub fn effect_unknown(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(code, message, false, true, true)
    }
}

impl std::fmt::Display for NodeExecutionFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for NodeExecutionFailure {}

#[async_trait]
pub trait GraphNodeExecutor: Send + Sync {
    /// Authoritative tool contracts currently available to this executor.
    async fn current_tool_contracts(&self) -> anyhow::Result<Vec<super::planner::ToolContract>> {
        Ok(Vec::new())
    }

    fn effect_identity(&self, node: &GraphNode, input: &Value) -> anyhow::Result<String> {
        super::stable_hash(&serde_json::json!({"kind":node.kind,"input":input}))
    }

    async fn execute(
        &self,
        request: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure>;
}
