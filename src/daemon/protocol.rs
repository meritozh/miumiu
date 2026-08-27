use serde::{Deserialize, Serialize};

use crate::agent::subagent::{SubAgentEvent, SubAgentInfo};
use crate::features::FeatureSnapshot;
use crate::llm::registry::{KeySource, ModelSource};
use crate::llm::types::{ModelInfo, ProviderId, RouteConfig};
use crate::mcp::client::McpConnectionStatus;
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::metrics::MetricsSnapshot;
use crate::runtime::store::{ChatSessionSummary, ChatTurnEntry, ToolCallEntry};
use crate::runtime::task_broker::{TaskEvent, TaskInfo};
use crate::skills::SkillPackage;

pub const DAEMON_API_VERSION: u32 = 1;
pub const DAEMON_API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const DAEMON_REQUEST_ID_HEADER: &str = "x-miumiu-request-id";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSummary {
    pub id: ProviderId,
    pub key_source: KeySource,
    pub enabled: bool,
    pub authenticated: bool,
    pub model_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSummary {
    pub info: ModelInfo,
    pub source: ModelSource,
    pub selectable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSummary {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RhaiWorkflowSummary {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonBootstrap {
    pub api_version: u32,
    pub process_id: u32,
    pub bundle_name: String,
    pub data_root: String,
    pub workspace_root: String,
    pub default_session_id: String,
    pub feature_snapshot: FeatureSnapshot,
    pub tools: Vec<crate::agent::types::AgentTool>,
    pub sessions: Vec<ChatSessionSummary>,
    pub tasks: Vec<TaskInfo>,
    pub sub_agents: Vec<SubAgentInfo>,
    pub providers: Vec<ProviderSummary>,
    pub models: Vec<ModelSummary>,
    pub chat_route: Option<RouteConfig>,
    pub metrics: MetricsSnapshot,
    pub mcp: Vec<McpConnectionStatus>,
    pub skills: Vec<SkillPackage>,
    pub workflows: Vec<WorkflowSummary>,
    pub rhai_workflows: Vec<RhaiWorkflowSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub session_id: String,
    pub conversations: Vec<ConversationTurnRecord>,
    pub tools: Vec<crate::agent::types::AgentTool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRouteRequest {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecuteRequest {
    pub operation_id: String,
    pub session_id: String,
    pub tool: String,
    pub input: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecuteResponse {
    pub operation_id: String,
    pub result: crate::tools::types::ToolResult,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum SessionHistoryRequest {
    Undo,
    Compact { keep_recent: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryResponse {
    pub input: Option<String>,
    pub removed_messages: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEventPayload {
    Conversation(ConversationEvent),
    Task(TaskEvent),
    SubAgent(SubAgentEvent),
    ResyncRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEvent {
    pub sequence: u64,
    pub payload: DaemonEventPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentLogs {
    pub turns: Vec<ChatTurnEntry>,
    pub tools: Vec<ToolCallEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceFiles {
    pub files: Vec<String>,
}

#[cfg(test)]
pub(crate) async fn bootstrap_for_test(
    runtime: &crate::runtime::chat_runtime::Runtime,
) -> DaemonBootstrap {
    let providers = runtime
        .llm_registry
        .list_providers()
        .into_iter()
        .map(|provider| ProviderSummary {
            id: provider.id,
            key_source: provider.key_source.clone(),
            enabled: provider.enabled,
            authenticated: provider.is_authenticated(),
            model_count: provider.model_count,
        })
        .collect();
    let models = runtime
        .llm_registry
        .list_models(None)
        .into_iter()
        .map(|model| ModelSummary {
            info: model.info.clone(),
            source: model.source,
            selectable: runtime
                .llm_registry
                .provider(model.info.provider)
                .is_some_and(|provider| provider.enabled && provider.is_authenticated()),
        })
        .collect();
    DaemonBootstrap {
        api_version: DAEMON_API_VERSION,
        process_id: std::process::id(),
        bundle_name: runtime.bundle_name().to_string(),
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: runtime.default_session().session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: runtime.default_session().agent.tool_definitions(),
        sessions: runtime
            .store
            .list_chat_sessions(100)
            .await
            .unwrap_or_default(),
        tasks: runtime.task_broker.snapshot(),
        sub_agents: runtime.sub_agents.snapshot(),
        providers,
        models,
        chat_route: runtime
            .llm_registry
            .route_for(crate::llm::types::TaskType::Chat),
        metrics: runtime.metrics.snapshot(),
        mcp: match runtime.mcp_manager() {
            Ok(manager) => manager.get_statuses().await,
            Err(_) => Vec::new(),
        },
        skills: runtime.skills().to_vec(),
        workflows: Vec::new(),
        rhai_workflows: Vec::new(),
    }
}
