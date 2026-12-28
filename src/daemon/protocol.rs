use serde::{Deserialize, Serialize};

use crate::features::FeatureSnapshot;
use crate::llm::types::RouteConfig;
pub use miumiu_client::{
    deserialize_double_option, ControlStatus, CreateProjectRequest, ModelRouteRequest, ModelSummary,
    ProviderSettingsPatch, ProviderSettingsView, ProviderSummary, SettingsSnapshot, SetupRequest,
    SetupResponse, UpdateProjectRequest, UpdateSettingsRequest, UpdateSettingsResponse,
    WorkspaceFiles, WorkspaceFilesQuery,
};
use crate::mcp::client::McpConnectionStatus;
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::metrics::MetricsSnapshot;
use crate::runtime::store::{ChatSessionSummary, ProjectRecord};
use crate::skills::SkillPackage;

pub use miumiu_contracts::daemon::{
    capability_matches, path_segment, read_capability, validate_request_id,
    SetupProviderOption, DAEMON_API_VERSION,
    DAEMON_API_VERSION_HEADER, DAEMON_REQUEST_ID_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER,
};
pub use miumiu_contracts::log::RecentLogs;

/// Transport budgets are independent of the size of durable originals.
pub(crate) const MAX_SESSION_PAGE_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_TRANSPORT_FIELD_BYTES: usize = 16 * 1024;
pub(crate) const MAX_RUNTIME_EVENT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonBootstrap {
    pub api_version: u32,
    pub process_id: u32,
    pub data_root: String,
    pub workspace_root: String,
    pub default_session_id: String,
    pub feature_snapshot: FeatureSnapshot,
    pub tools: Vec<crate::agent::types::AgentTool>,
    #[serde(default)]
    pub projects: Vec<ProjectRecord>,
    pub sessions: Vec<ChatSessionSummary>,
    pub providers: Vec<ProviderSummary>,
    pub models: Vec<ModelSummary>,
    pub chat_route: Option<RouteConfig>,
    pub metrics: MetricsSnapshot,
    pub mcp: Vec<McpConnectionStatus>,
    pub skills: Vec<SkillPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSnapshot {
    pub session_id: String,
    pub conversations: Vec<ConversationTurnRecord>,
    pub tools: Vec<crate::agent::types::AgentTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// When the session's history expired (ms): it opens empty and takes no message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired_at_ts: Option<u64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionPageQuery {
    pub cursor: Option<String>,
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
    pub removed_messages: usize,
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
    HarnessChanged(crate::daemon::harness::SessionHarnessView),
    DesktopLayoutChanged { revision: u64 },
    ProjectsChanged(Vec<ProjectRecord>),
    SessionsChanged(Vec<ChatSessionSummary>),
    /// A request waits for the owner in the session the stream follows (or
    /// in one of its child sessions).
    ApprovalRequested(miumiu_contracts::approval::ApprovalView),
    /// A request `approval_requested` announced no longer waits.
    ApprovalResolved(miumiu_contracts::approval::ApprovalResolution),
    /// What waits for the owner changed somewhere: `GET /v1/approvals` reads
    /// it as it is now.
    ApprovalsChanged,
    ResyncRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonEvent {
    pub sequence: u64,
    pub payload: DaemonEventPayload,
}


/// Duplicate /chat responses identify the original run and session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatReplayReceipt {
    pub request: crate::runtime::chat_requests::ChatRequestReceipt,
    pub status: crate::runtime::run::RunStatus,
    pub session_read: serde_json::Value,
}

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
    pub cached_input_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub candidate_delta_tokens: Option<i64>,
}
