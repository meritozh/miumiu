use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::agent::subagent::{SubAgentEvent, SubAgentInfo};
use crate::features::FeatureSnapshot;
use crate::llm::registry::{KeySource, ModelSource};
use crate::llm::types::{ModelInfo, ProviderId, ReasoningEffort, RouteConfig};
use crate::mcp::client::McpConnectionStatus;
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::metrics::MetricsSnapshot;
use crate::runtime::store::{ChatSessionSummary, ProjectRecord};
use crate::runtime::task_broker::{TaskEvent, TaskInfo};
use crate::skills::SkillPackage;

pub use miumiu_contracts::daemon::{
    SetupProviderOption, DAEMON_API_VERSION, DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER,
};
/// Transport budgets are independent of the size of durable originals.
// Retain the control-plane ceiling for the first page's existing tool catalog.
// History pages are also bounded by item count and per-field previews.
pub(crate) const MAX_SESSION_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_TRANSPORT_FIELD_BYTES: usize = 16 * 1024;
pub(crate) const MAX_RUNTIME_EVENT_BYTES: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetupRequest {
    pub provider: ProviderId,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub add_cua_mcp: bool,
    pub cua_path: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupResponse {
    pub saved: bool,
    #[serde(default)]
    pub restart_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettingsView {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub uses_subscription: bool,
    #[serde(default)]
    pub default_base_url: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_masked: Option<String>,
    pub enabled: bool,
    pub authenticated: bool,
    pub key_source: KeySource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    pub appearance: String,
    pub workspace_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_route: Option<RouteConfig>,
    pub providers: Vec<ProviderSettingsView>,
    pub data_root: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderSettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clear_api_key: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub base_url: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSettingsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub workspace_root: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_route: Option<ModelRouteRequest>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub providers: HashMap<String, ProviderSettingsPatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettingsResponse {
    pub saved: bool,
    pub restart_required: bool,
    pub settings: SettingsSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlStatus {
    pub api_version: u32,
    pub data_root: String,
    #[serde(default)]
    pub needs_setup: bool,
    #[serde(default)]
    pub appearance: String,
    #[serde(default)]
    pub setup_providers: Vec<SetupProviderOption>,
}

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
    /// Empty for older API v2 daemons that did not publish build capabilities.
    #[serde(default)]
    pub compiled_features: Vec<String>,
    pub data_root: String,
    pub workspace_root: String,
    pub default_session_id: String,
    pub feature_snapshot: FeatureSnapshot,
    pub tools: Vec<crate::agent::types::AgentTool>,
    #[serde(default)]
    pub projects: Vec<ProjectRecord>,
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
    /// A page may continue the last turn's items. Clients merge by run/item id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPageQuery {
    pub cursor: Option<String>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateProjectRequest {
    pub name: String,
    #[serde(default)]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateProjectRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub workspace_root: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub instructions: Option<Option<String>>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatNewRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateSessionRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub title: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub project_id: Option<Option<String>>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceFilesQuery {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRouteRequest {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionCommandRequest {
    pub operation_id: String,
    pub command: SessionCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionCommand {
    Shell { input: String },
    Workflow { name: String },
    GraphSnapshot { run_id: String, input: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionNoticeRequest {
    pub text: String,
    pub level: crate::runtime::conversation::NoticeLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum SessionHistoryRequest {
    Undo,
    Compact {
        keep_recent: usize,
    },
    TruncateFrom {
        #[serde(rename = "runId")]
        run_id: String,
    },
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForkSessionRequest {
    #[serde(default)]
    pub up_to_run_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryResponse {
    pub input: Option<String>,
    pub removed_messages: usize,
    #[serde(default)]
    pub compaction_requested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextReadResponse {
    pub ok: bool,
    pub value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextTextRequest {
    pub session: String,
    pub sequence: u64,
    pub offset: u64,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextTextResponse {
    pub text: String,
    pub offset: u64,
    pub next_offset: Option<u64>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphConstraintsRequest {
    pub expected_revision: u64,
    pub constraints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphConstraintsResponse {
    pub ok: bool,
    pub run: crate::runtime::graph::model::GraphRun,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
// The nested domain events also use `event`; keep them in a value member so
// their discriminator cannot overwrite the daemon event discriminator.
#[serde(tag = "event", content = "value", rename_all = "snake_case")]
pub enum DaemonEventPayload {
    Conversation(ConversationEvent),
    Task(TaskEvent),
    SubAgent(SubAgentEvent),
    WorkChanged(crate::work::WorkSync),
    HarnessChanged(crate::daemon::harness::SessionHarnessView),
    ProjectsChanged(Vec<ProjectRecord>),
    SessionsChanged(Vec<ChatSessionSummary>),
    ResyncRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEvent {
    pub sequence: u64,
    pub payload: DaemonEventPayload,
}

pub use miumiu_contracts::log::RecentLogs;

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
        compiled_features: runtime
            .compiled_features()
            .iter()
            .map(|id| (*id).into())
            .collect(),
        data_root: runtime.paths().root.clone(),
        workspace_root: runtime.workspace_root().to_string_lossy().into_owned(),
        default_session_id: runtime.default_session().session_id().to_string(),
        feature_snapshot: runtime.feature_snapshot().clone(),
        tools: runtime.default_session().agent.tool_definitions(),
        projects: runtime.store.list_projects().await.unwrap_or_default(),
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

/// Duplicate /chat responses identify the original Run and durable receipts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatReplayReceipt {
    pub request: crate::runtime::chat_requests::ChatRequestReceipt,
    pub status: crate::runtime::run::RunStatus,
    pub session_read: serde_json::Value,
    pub work_receipts: Vec<serde_json::Value>,
}

/// Current ordinary-chat projection. No opaque pins, user/tool originals or
/// work-owned records are serialized across this endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingContextView {
    pub run_id: String,
    pub revision: u64,
    pub goal: Option<String>,
    pub constraints: Vec<String>,
    pub plan: Vec<String>,
    pub progress: Vec<String>,
    pub source_count: usize,
    pub latest_dispatch: Option<WorkingDispatchView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingDispatchView {
    pub status: String,
    pub estimated_input_tokens: u64,
    pub provider_input_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub candidate_delta_tokens: Option<i64>,
}
