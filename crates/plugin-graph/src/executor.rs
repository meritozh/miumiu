use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::model::GraphNode;

#[derive(Debug, Clone)]
pub struct NodeExecutionRequest {
    pub execution_id: String,
    pub run_id: String,
    pub thread_id: String,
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
    pub fn permanent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            effect_may_have_started: false,
            effect_unknown: false,
        }
    }

    pub fn transient(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: true,
            effect_may_have_started: true,
            effect_unknown: false,
        }
    }

    pub fn post_dispatch_permanent(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            effect_may_have_started: true,
            effect_unknown: false,
        }
    }

    pub fn effect_unknown(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
            effect_may_have_started: true,
            effect_unknown: true,
        }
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
    /// Authoritative contracts available to this executor now. Static executors
    /// may return None and use the snapshot supplied to GraphEngine instead.
    async fn current_tool_contracts(
        &self,
    ) -> anyhow::Result<Option<Vec<super::planner::ToolContract>>> {
        Ok(None)
    }

    fn effect_identity(&self, node: &GraphNode, input: &Value) -> anyhow::Result<String> {
        super::binding::stable_hash(&serde_json::json!({"kind":node.kind,"input":input}))
    }

    async fn execute(
        &self,
        request: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_constructors_preserve_recovery_semantics() {
        assert!(NodeExecutionFailure::transient("network", "offline").retryable);
        assert!(NodeExecutionFailure::transient("network", "offline").effect_may_have_started);
        assert!(NodeExecutionFailure::effect_unknown("timeout", "unknown").effect_unknown);
        assert!(!NodeExecutionFailure::permanent("schema", "bad").retryable);
        assert!(!NodeExecutionFailure::permanent("schema", "bad").effect_may_have_started);
    }
}
