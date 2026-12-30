use miumiu_core::llm::ReasoningEffort;
use miumiu_core::permission::{EffectiveMode, InteractionMode, RuntimeMode};
pub use miumiu_core::profiles::SessionMemory;
use miumiu_core::{AgentOption, AgentOptionValue};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub path: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub is_image: bool,
    /// Frozen at selection. The input command sends only the image bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_base64: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Open {
    pub fork: Option<ForkRequest>,
    /// Absent on an exact fork. Supplying options freezes a complete new head.
    pub options: Option<Options>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkRequest {
    pub session: Uuid,
    /// Null selects the most recent TurnEnd, or the empty prefix before turn one.
    pub at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fork {
    pub session: Uuid,
    pub at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Options {
    pub project_id: Option<String>,
    #[serde(default)]
    pub agent: Agent,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub memory: SessionMemory,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Agent {
    #[default]
    Builtin,
    Pinned {
        model: String,
        #[serde(rename = "reasoningEffort", default)]
        reasoning_effort: Option<ReasoningEffort>,
    },
    External {
        profile: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mode {
    pub runtime: Option<RuntimeMode>,
    pub interaction: Option<InteractionMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ModeChange {
    Applied,
    /// The original session is unchanged. These are the resolved options
    /// for an explicit cold fork, including any omitted dimension.
    NeedsBranch {
        mode: EffectiveMode,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Title {
    /// Only an explicit null clears a title. A missing field is not an edit.
    #[serde(deserialize_with = "Option::deserialize")]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RouteBinding {
    Default,
    Pinned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRoute {
    pub binding: RouteBinding,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Head {
    pub id: Uuid,
    pub parent: Option<Uuid>,
    pub project_id: Option<String>,
    pub workspace_root: String,
    pub agent: String,
    pub route: Option<SessionRoute>,
    pub ceiling: EffectiveMode,
    /// Frozen profile grant, independent of model trust and card disclosure.
    pub memory: bool,
    pub forked_from: Option<Fork>,
    pub epoch: u64,
    pub visible_from: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub head: Head,
    pub root: Uuid,
    pub title: Option<String>,
    pub mode: EffectiveMode,
    pub through: u64,
    pub last_turn: u64,
    pub state: Option<TurnState>,
    pub queued: usize,
    /// In queue order, so a second client can withdraw by receipt without
    /// copying the contents of pending submissions into every summary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<Uuid>,
    pub last_activity_ms: u64,
    pub expired_at_ms: Option<u64>,
    pub recovery_blocked: bool,
    #[serde(default)]
    pub agent_options: std::collections::BTreeMap<String, AgentOptionValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentOptionChange {
    pub option: String,
    pub value: Option<AgentOptionValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TurnState {
    Running,
    Stopping,
    Ended(Outcome),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Input {
    pub receipt_id: Uuid,
    pub parts: Vec<InputPart>,
    pub reply_to: Option<u64>,
    pub when_busy: WhenBusy,
    #[serde(default)]
    pub self_contained: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum InputPart {
    Text {
        text: String,
    },
    /// File bytes, never a client-supplied storage handle or server path.
    Image {
        base64: String,
    },
    File {
        name: String,
        path: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum WhenBusy {
    Queue,
    Steer,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Withdraw {
    pub receipt_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum Receipt {
    Pending,
    Accepted { seq: u64 },
    Withdrawn,
    Tombstone,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum GateCommand {
    Answer {
        revision: u64,
        answer: Answer,
    },
    Resolve {
        evidence: String,
        resolution: Resolution,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Answer {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
    Text(String),
    DeclineWithReason(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Resolution {
    Applied,
    Absent,
    AbandonedWithRisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RequestKind {
    Command,
    FileChange,
    Permission,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalReason {
    Policy,
    Reapproval,
    AgentRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "camelCase")]
pub enum ApprovalBody {
    Command(String),
    Input(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub kind: RequestKind,
    pub action: String,
    pub body: Option<ApprovalBody>,
    pub paths: Vec<String>,
    pub reason: ApprovalReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Ask {
    Approval {
        call: Uuid,
        description: String,
        request: Option<ApprovalRequest>,
        #[serde(rename = "sessionGrant")]
        session_grant: bool,
    },
    Question {
        text: String,
    },
    ConfirmEffect {
        call: Uuid,
        claim: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate {
    pub id: Uuid,
    pub root: Uuid,
    pub session: Uuid,
    pub turn: u64,
    pub revision: u64,
    pub ask: Ask,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Confirm {
    pub digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Purge {
    pub root: Uuid,
    pub sessions: Vec<Uuid>,
    pub forks: Vec<Uuid>,
    pub memories: std::collections::BTreeMap<Uuid, u64>,
    pub blocked: Vec<Uuid>,
    pub digest: String,
    pub visibility_epoch: u64,
    pub purged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct History {
    pub entries: Vec<Entry>,
    pub before: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub seq: u64,
    pub turn: u64,
    pub at_ms: u64,
    #[serde(flatten)]
    pub content: Content,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Content {
    WithdrawnOnRestart {
        receipt_id: Uuid,
    },
    Input {
        receipt_id: Uuid,
        author: Author,
        parts: Vec<Part>,
    },
    Context {
        category: ContextKind,
        text: String,
    },
    Model {
        step: u32,
        items: Vec<ModelItem>,
        usage: Usage,
    },
    Intent {
        call: Uuid,
        attempt: u32,
        tool: String,
        target: String,
    },
    ExternalPrompt {
        call: Uuid,
        package: String,
        through: u64,
    },
    External {
        call: Uuid,
        update: ExternalUpdate,
    },
    Outcome {
        call: Uuid,
        attempt: u32,
        status: ToolStatus,
        text: String,
        blob: Option<String>,
    },
    Gate {
        gate: Uuid,
        ask: Ask,
    },
    Verdict {
        gate: Uuid,
        verdict: Verdict,
        by_owner: bool,
    },
    Child {
        call: Uuid,
        session: Uuid,
        brief: String,
    },
    ChildEnd {
        call: Uuid,
        outcome: Outcome,
        summary: String,
        artifacts: Vec<String>,
    },
    Compaction {
        epoch: u64,
        summary: String,
        first_kept: u64,
    },
    TurnEnd {
        outcome: Outcome,
        usage: Usage,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Author {
    Owner,
    Quote,
    ChildBrief,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContextKind {
    Time,
    ModeChanged,
    WorkspaceChanged,
    MemoryDelta,
    Recall,
    BudgetNotice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Part {
    Text { text: String },
    Media { mime: String, blob: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ModelItem {
    Text {
        text: String,
    },
    Reasoning {
        summary: Vec<String>,
    },
    ToolCall {
        call: Uuid,
        name: String,
        arguments: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolStatus {
    Ok,
    Error,
    Interrupted,
    EffectUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Verdict {
    Answer(Answer),
    Resolved {
        evidence: String,
        resolution: Resolution,
    },
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExternalUpdate {
    Accepted,
    ConfigOptions {
        options: Vec<AgentOption>,
    },
    Activity {
        title: String,
        status: String,
        locations: Vec<String>,
    },
    ContextUsage {
        used: u64,
        size: u64,
    },
    Usage(Usage),
    Decided {
        description: String,
        allowed: bool,
    },
    Requested,
    Widened {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Completed,
    Failed(String),
    Cancelled,
    Interrupted,
    Faulted(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}
