//! Workflow step DTOs shared by the graph leaf executor and the workflow
//! feature. Moved here from `plugin-feature-workflow` (Phase 7a) to break the
//! graph ↔ workflow crate cycle: `plugin-feature-workflow` already depends on
//! `plugin-graph`, so it re-exports these types from here.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Upper bound on `memorySearch` step recall count.
pub const MAX_MEMORY_RECALL_LIMIT: usize = 25;

fn deserialize_memory_recall_limit<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let limit = Option::<usize>::deserialize(deserializer)?;
    if limit == Some(0) {
        return Err(serde::de::Error::custom(
            "memorySearch limit must be positive",
        ));
    }
    if limit.is_some_and(|limit| limit > MAX_MEMORY_RECALL_LIMIT) {
        return Err(serde::de::Error::custom(format!(
            "memorySearch limit must not exceed {MAX_MEMORY_RECALL_LIMIT}"
        )));
    }
    Ok(limit)
}

fn default_http_method() -> String {
    "GET".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WorkflowStep {
    Tool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        prompt: String,
    },
    McpTool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    HttpFetch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        url: String,
        #[serde(default = "default_http_method")]
        method: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
    },
    MemorySearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        query: String,
        #[serde(default, deserialize_with = "deserialize_memory_recall_limit")]
        limit: Option<usize>,
    },
}

impl WorkflowStep {
    pub fn id(&self, idx: usize) -> String {
        let explicit = match self {
            WorkflowStep::Tool { id, .. }
            | WorkflowStep::Agent { id, .. }
            | WorkflowStep::McpTool { id, .. }
            | WorkflowStep::HttpFetch { id, .. }
            | WorkflowStep::MemorySearch { id, .. } => id,
        };
        explicit.clone().unwrap_or_else(|| format!("step-{idx}"))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            WorkflowStep::Tool { .. } => "tool",
            WorkflowStep::Agent { .. } => "agent",
            WorkflowStep::McpTool { .. } => "mcpTool",
            WorkflowStep::HttpFetch { .. } => "httpFetch",
            WorkflowStep::MemorySearch { .. } => "memorySearch",
        }
    }
}
