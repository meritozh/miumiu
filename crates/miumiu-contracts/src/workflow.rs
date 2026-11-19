use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDefinition {
    pub id: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<WorkflowSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Value>,
    #[serde(default)]
    pub datasources: Vec<WorkflowDatasource>,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
    #[serde(default)]
    pub retry: RetryPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDatasource {
    pub id: String,
    #[serde(flatten)]
    pub config: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicy {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
        }
    }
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

fn default_enabled() -> bool {
    true
}

fn default_max_attempts() -> u32 {
    1
}

fn default_http_method() -> String {
    "GET".to_string()
}

pub const MAX_MEMORY_RECALL_LIMIT: usize = 25;

use tokio::sync::mpsc;
/// An event that can trigger a workflow.
#[derive(Debug, Clone)]
pub struct WorkflowEvent {
    pub source: String,
    pub workflow_name: String,
    pub payload: serde_json::Value,
    pub triggered_at_ts: i64,
}

// ── EventSource trait ────────────────────────────────────────────────

/// Something that can produce events over time.
#[async_trait::async_trait]
pub trait EventSource: Send + Sync {
    /// Human-readable name for logging.
    fn name(&self) -> &str;

    /// Start producing events. Sends events on `tx`. Runs until `shutdown`
    /// resolves.
    async fn run(
        &self,
        tx: mpsc::Sender<WorkflowEvent>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()>;
}
