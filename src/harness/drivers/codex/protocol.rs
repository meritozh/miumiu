//! The `codex app-server` protocol the Codex driver speaks: the stable v2
//! surface, as a client that does not declare `experimentalApi` sees it.
//! The types are written by hand after the schema Codex 0.179.0 generates
//! (`tests/fixtures/codex-0.179.0/`) and cover only the messages the driver
//! sends or reads. Nothing here does I/O.
//!
//! Lines carry no `jsonrpc` field. A line is first told apart by the keys it
//! has (a request has `id` and `method`, a notification only `method`, a
//! response only `id`), then dispatched on the method name, and only then are
//! the params of a known method decoded (R25: on a method-tagged enum whose
//! variants carry params, `#[serde(other)]` cannot catch an unknown method).
//! What Codex may add never stops decoding: structs ignore fields they do not
//! declare (Codex sends experimental fields to stable clients too), string
//! enums read an unknown value as `Unknown`, an unknown method is `Other` or
//! `Unsupported`, and the params of a known method that do not fit are
//! `Malformed` with the reason, so such a request can still be answered.
use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, de::IgnoredAny, Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::PathBuf};

/// The name MiuMiu gives itself in `initialize`. Codex starts its user agent
/// with it: `miumiu/<Codex version> (…)`.
const CLIENT_NAME: &str = "miumiu";
/// JSON-RPC: the method is not one the receiver serves.
const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: the params do not fit the method.
const INVALID_PARAMS: i64 = -32602;

/// The id of a request. Codex numbers the requests it makes, but the
/// protocol allows a string too, and an answer echoes the id as it came.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum RequestId {
    Number(i64),
    Text(String),
}

/// The error a response carries; its `data` is not read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    /// Whether Codex refused something only an experimental client may use:
    /// a granular approval policy, an experimental method or field. The
    /// version gate counts it as an incompatible Codex.
    pub(crate) fn requires_experimental_api(&self) -> bool {
        self.message.contains("requires experimentalApi capability")
    }
}

/// One line from the app-server.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// Codex asks, and waits for the answer.
    Request { id: RequestId, request: ServerRequest },
    Notification(Notification),
    /// The answer to a request the client made.
    Response { id: RequestId, result: Result<Value, RpcError> },
}

/// A line split into its parts, before the method is known.
#[derive(Deserialize)]
struct Envelope {
    id: Option<RequestId>,
    method: Option<String>,
    #[serde(default)]
    params: Value,
    /// Present even when it is `null`, which a plain `Option` reads as absent.
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    error: Option<RpcError>,
}

fn present<'de, D: Deserializer<'de>>(value: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(value).map(Some)
}

impl Incoming {
    /// Reads one line. Fails only on a line that is not a message at all; an
    /// unknown method or params that do not fit decode as their own variants.
    pub(crate) fn decode(line: Value) -> Result<Self> {
        let Envelope { id, method, params, result, error } =
            serde_json::from_value(line).context("Codex sent a line that is not a JSON-RPC message")?;
        match (id, method) {
            (Some(id), Some(method)) => Ok(Self::Request { id, request: ServerRequest::decode(method, params) }),
            (None, Some(method)) => Ok(Self::Notification(Notification::decode(method, params))),
            (Some(id), None) => match (error, result) {
                (Some(error), _) => Ok(Self::Response { id, result: Err(error) }),
                (None, Some(result)) => Ok(Self::Response { id, result: Ok(result) }),
                (None, None) => bail!("Codex answered request {id:?} with neither a result nor an error"),
            },
            (None, None) => bail!("Codex sent a line with neither an id nor a method"),
        }
    }
}

fn params<T: DeserializeOwned>(params: Value) -> serde_json::Result<T> {
    serde_json::from_value(params)
}

/// What Codex asks of the client.
#[derive(Debug)]
pub(crate) enum ServerRequest {
    /// `item/commandExecution/requestApproval`.
    CommandApproval(CommandApproval),
    /// `item/fileChange/requestApproval`.
    FileChangeApproval(FileChangeApproval),
    /// `item/permissions/requestApproval`.
    PermissionsApproval(PermissionsApproval),
    /// `item/tool/requestUserInput`.
    UserInput(UserInputRequest),
    /// `mcpServer/elicitation/request`: an MCP server of the owner's Codex
    /// configuration asks for input.
    Elicitation(Elicitation),
    /// `applyPatchApproval`, the v1 form of a file-change approval.
    LegacyPatchApproval(LegacyPatchApproval),
    /// `execCommandApproval`, the v1 form of a command approval.
    LegacyCommandApproval(LegacyCommandApproval),
    /// A request the driver does not serve: a dynamic tool call (it
    /// registers none), a ChatGPT token refresh (it hands Codex no tokens),
    /// an attestation (it asks for none), or a method it does not know.
    Unsupported { method: String },
    /// A known method whose params do not fit.
    Malformed { method: String, reason: String },
}

impl ServerRequest {
    fn decode(method: String, value: Value) -> Self {
        let decoded = match method.as_str() {
            "item/commandExecution/requestApproval" => params(value).map(Self::CommandApproval),
            "item/fileChange/requestApproval" => params(value).map(Self::FileChangeApproval),
            "item/permissions/requestApproval" => params(value).map(Self::PermissionsApproval),
            "item/tool/requestUserInput" => params(value).map(Self::UserInput),
            "mcpServer/elicitation/request" => params(value).map(Self::Elicitation),
            "applyPatchApproval" => params(value).map(Self::LegacyPatchApproval),
            "execCommandApproval" => params(value).map(Self::LegacyCommandApproval),
            _ => return Self::Unsupported { method },
        };
        decoded.unwrap_or_else(|e| Self::Malformed { method, reason: e.to_string() })
    }

    /// The error that answers a request the driver does not serve (method
    /// not found) or cannot read (invalid params); `None` for the requests
    /// it answers itself.
    pub(crate) fn refusal(&self) -> Option<RpcError> {
        match self {
            Self::Unsupported { method } => {
                Some(RpcError { code: METHOD_NOT_FOUND, message: format!("MiuMiu does not serve {method}") })
            }
            Self::Malformed { method, reason } => {
                Some(RpcError { code: INVALID_PARAMS, message: format!("MiuMiu cannot read {method}: {reason}") })
            }
            _ => None,
        }
    }
}

/// Codex asks before running a command, before sending input to one it
/// runs, before letting a sandboxed one reach a host, or before running it
/// again outside its sandbox. The command and its directory do not tell
/// these apart: `kind` marks input, `network_approval_context` a host (Codex
/// then leaves out the command and its directory), and `approval_id` any
/// approval after the item's first, that retry among them.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandApproval {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Null for the item's first approval; set for each later one (a retry
    /// outside the sandbox, a subcommand, input to it), which nothing else
    /// on the wire marks, so no consent for the session covers it.
    #[serde(default)]
    pub approval_id: Option<String>,
    /// What is under review; a Codex that does not say asks to run the
    /// command.
    #[serde(default)]
    pub kind: CommandApprovalKind,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// The host the command would reach, when that is what Codex asks.
    #[serde(default)]
    pub network_approval_context: Option<NetworkApprovalContext>,
}

/// What a command approval is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CommandApprovalKind {
    /// Running the command.
    #[default]
    Command,
    /// Sending input to a command already running.
    WriteStdin,
    /// What MiuMiu cannot tell, which no consent for the session covers.
    /// `humanCommand`, a checkpoint that wants a fresh decision each time,
    /// reads as this: Codex sends it only to a client that declares
    /// `requiredHumanApproval`, which needs `experimentalApi`.
    #[serde(other)]
    Unknown,
}

/// A host a sandboxed command would reach.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct NetworkApprovalContext {
    pub host: String,
    pub protocol: NetworkProtocol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum NetworkProtocol {
    Http,
    Https,
    Socks5Tcp,
    Socks5Udp,
    /// No consent for the session covers it.
    #[serde(other)]
    Unknown,
}

/// Codex asks before applying the changes of a `fileChange` item. The
/// request names only the item; the item and its changes came before it, in
/// `item/started` (`Notification::ItemStarted`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileChangeApproval {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    #[serde(default)]
    pub reason: Option<String>,
    /// A root Codex would write under for the rest of the session.
    #[serde(default)]
    pub grant_root: Option<String>,
}

/// Codex asks for more file-system or network access than its sandbox gives.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionsApproval {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub cwd: String,
    pub permissions: PermissionProfile,
    #[serde(default)]
    pub reason: Option<String>,
}

/// File-system and network access, as Codex requests it and as the client
/// grants it back; the empty profile grants nothing. Kept as Codex wrote it,
/// so a grant echoes the request exactly.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_system: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<Value>,
}

/// A tool asks the owner to answer questions; the driver answers none.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserInputRequest {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
}

/// An MCP server asks for input; the driver declines.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Elicitation {
    pub thread_id: String,
    /// The turn Codex saw it during, when it could tell.
    #[serde(default)]
    pub turn_id: Option<String>,
    pub server_name: String,
    #[serde(default)]
    pub message: Option<String>,
}

/// The v1 file-change approval: keyed by the thread (`conversationId`) and
/// the call, with the changes by path.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyPatchApproval {
    pub conversation_id: String,
    pub call_id: String,
    #[serde(default)]
    pub file_changes: BTreeMap<String, Value>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub grant_root: Option<String>,
}

/// The v1 command approval: the command as its argument vector.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LegacyCommandApproval {
    pub conversation_id: String,
    pub call_id: String,
    #[serde(default)]
    pub approval_id: Option<String>,
    pub command: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// What Codex tells the client without waiting for an answer.
#[derive(Debug)]
pub(crate) enum Notification {
    /// `item/agentMessage/delta`: more text of an agent message.
    AgentMessageDelta(AgentMessageDelta),
    /// `item/started`. A `fileChange` item names the changes that its
    /// approval request, which follows, does not.
    ItemStarted(ItemStarted),
    /// `item/completed`.
    ItemCompleted(ItemCompleted),
    /// `turn/completed`: the turn reached its terminal status.
    TurnCompleted(TurnCompleted),
    /// `thread/tokenUsage/updated`.
    TokenUsage(TokenUsageUpdated),
    /// `error`: an error of a turn.
    Error(TurnErrorEvent),
    /// A notification the driver does not read.
    Other { method: String },
    /// A known method whose params do not fit.
    Malformed { method: String, reason: String },
}

impl Notification {
    fn decode(method: String, value: Value) -> Self {
        let decoded = match method.as_str() {
            "item/agentMessage/delta" => params(value).map(Self::AgentMessageDelta),
            "item/started" => params(value).map(Self::ItemStarted),
            "item/completed" => params(value).map(Self::ItemCompleted),
            "turn/completed" => params(value).map(Self::TurnCompleted),
            "thread/tokenUsage/updated" => params(value).map(Self::TokenUsage),
            "error" => params(value).map(Self::Error),
            _ => return Self::Other { method },
        };
        decoded.unwrap_or_else(|e| Self::Malformed { method, reason: e.to_string() })
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentMessageDelta {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    pub delta: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemStarted {
    pub thread_id: String,
    pub turn_id: String,
    pub item: ThreadItem,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemCompleted {
    pub thread_id: String,
    pub turn_id: String,
    pub item: ThreadItem,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnCompleted {
    pub thread_id: String,
    pub turn: Turn,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenUsageUpdated {
    pub thread_id: String,
    pub turn_id: String,
    pub token_usage: ThreadTokenUsage,
}

/// The tokens of the latest model call (`last`) and of the whole thread
/// (`total`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct ThreadTokenUsage {
    pub last: TokenCount,
    pub total: TokenCount,
}

/// One count of tokens; its cached and reasoning parts are not read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenCount {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// An error of a turn. Codex reports each of its own retries this way
/// (`will_retry`) before the error it gives up on.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnErrorEvent {
    pub thread_id: String,
    pub turn_id: String,
    pub error: TurnError,
    pub will_retry: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct TurnError {
    pub message: String,
}

/// A thread as `thread/start` and `thread/resume` report it; only its id is
/// read.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct Thread {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Turn {
    pub id: String,
    pub status: TurnStatus,
    /// As many of the turn's items as `items_view` says.
    #[serde(default)]
    pub items: Vec<ThreadItem>,
    /// Unless it is `Full`, the turn may have more items than `items`
    /// holds, its answer among them.
    #[serde(default)]
    pub items_view: ItemsView,
    #[serde(default)]
    pub error: Option<TurnError>,
}

/// How many of a turn's items Codex put in its `items`, and how many the
/// client asks `thread/turns/list` for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ItemsView {
    /// None: `turn/start`'s receipt, `turn/started` and `turn/completed`.
    NotLoaded,
    /// The message that opened the turn and the last agent message:
    /// `thread/turns/list` unless asked otherwise.
    Summary,
    /// Every item Codex keeps; also what a Codex that does not say means.
    #[default]
    Full,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
    #[serde(other)]
    Unknown,
}

/// An item of a turn. Only the user's message, the agent's text and the
/// changes to files are read.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum ThreadItem {
    /// The turn's input. `client_id` is the `clientUserMessageId` the client
    /// gave `turn/start`; the turn's own `clientTurnId` stays null.
    UserMessage {
        id: String,
        #[serde(default)]
        client_id: Option<String>,
    },
    /// Text of the agent. `phase` is `None` when the model does not say.
    AgentMessage {
        id: String,
        text: String,
        #[serde(default)]
        phase: Option<MessagePhase>,
    },
    /// Changes to files, by path; their diffs are not read.
    FileChange { id: String, changes: Vec<FileUpdateChange> },
    #[serde(other)]
    Unknown,
}

/// Whether an agent message is commentary, part of the answer or the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MessagePhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
    #[serde(other)]
    Unknown,
}

/// A file a `fileChange` item changes.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct FileUpdateChange {
    pub path: String,
    pub kind: PatchChangeKind,
}

/// What a change does to its file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum PatchChangeKind {
    Add,
    Delete,
    /// Edits the file, and moves it to `move_path` (snake_case on the wire)
    /// when that is set.
    Update {
        #[serde(default)]
        move_path: Option<String>,
    },
    /// No consent for the session covers it.
    #[serde(other)]
    Unknown,
}

/// A request the client makes: its method, its params (the value itself)
/// and what Codex answers with.
pub(crate) trait Call: Serialize {
    const METHOD: &'static str;
    type Response: DeserializeOwned;
}

/// The line that makes `call` as request `id`.
pub(crate) fn request<C: Call>(id: i64, call: &C) -> Result<Value> {
    let params = serde_json::to_value(call).with_context(|| format!("cannot write {}", C::METHOD))?;
    Ok(json!({"id": id, "method": C::METHOD, "params": params}))
}

/// Reads what Codex answered `C`'s request with.
pub(crate) fn response<C: Call>(result: Value) -> Result<C::Response> {
    serde_json::from_value(result).with_context(|| format!("Codex answered {} with an unexpected result", C::METHOD))
}

/// The notification that ends the handshake, sent after `initialize`'s answer.
pub(crate) fn initialized() -> Value {
    json!({"method": "initialized"})
}

/// The line that answers Codex's request `id` with `result`.
pub(crate) fn answer<T: Serialize>(id: &RequestId, result: &T) -> Value {
    json!({"id": id, "result": result})
}

/// The line that refuses Codex's request `id`.
pub(crate) fn refuse(id: &RequestId, error: &RpcError) -> Value {
    json!({"id": id, "error": error})
}

/// `initialize`, as a stable client.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Initialize {
    client_info: ClientInfo,
    capabilities: Capabilities,
}

#[derive(Clone, Debug, Serialize)]
struct ClientInfo {
    name: &'static str,
    title: &'static str,
    version: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    experimental_api: bool,
}

impl Initialize {
    /// MiuMiu without `experimentalApi`: Codex then refuses every
    /// experimental method, field and policy.
    pub(crate) fn stable() -> Self {
        Self {
            client_info: ClientInfo { name: CLIENT_NAME, title: "MiuMiu", version: env!("CARGO_PKG_VERSION") },
            capabilities: Capabilities { experimental_api: false },
        }
    }
}

impl Call for Initialize {
    const METHOD: &'static str = "initialize";
    type Response = InitializeResponse;
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResponse {
    pub user_agent: String,
    pub codex_home: PathBuf,
}

impl InitializeResponse {
    /// The Codex version, from the user agent's first word,
    /// `miumiu/<version>`.
    pub(crate) fn codex_version(&self) -> Option<&str> {
        self.user_agent.split_whitespace().next()?.strip_prefix(CLIENT_NAME)?.strip_prefix('/')
    }
}

/// When Codex asks before acting. The granular policy is left out: Codex
/// refuses it to a client without `experimentalApi`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AskForApproval {
    /// Asks before anything but the commands Codex trusts to only read.
    Untrusted,
    /// Asks when a command needs more than its sandbox gives.
    OnRequest,
    /// Never asks; what the sandbox does not allow fails.
    Never,
}

/// Who answers when Codex asks: the client (`user`, which the driver puts
/// to the owner), or Codex's own reviewing subagent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ApprovalsReviewer {
    User,
    AutoReview,
}

/// The sandbox a turn's commands run in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum SandboxPolicy {
    DangerFullAccess,
    ReadOnly { network_access: bool },
    WorkspaceWrite { writable_roots: Vec<PathBuf>, network_access: bool },
}

/// A thread's sandbox, as `thread/start` and `thread/resume` take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

/// The permissions a turn runs with: when Codex asks, who answers, and the
/// sandbox. Every `turn/start` carries all three (design §3.6), so a turn
/// never inherits what an earlier turn of the thread set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnPolicy {
    pub approval_policy: AskForApproval,
    pub approvals_reviewer: ApprovalsReviewer,
    pub sandbox_policy: SandboxPolicy,
}

/// What a thread overrides of the owner's Codex config (`config` of
/// `thread/start` and `thread/resume`, which the stable schema leaves
/// free-form): every MCP server off. Codex merges the override into the
/// owner's config table by table, so an empty `mcp_servers` turns nothing
/// off: each server the owner configured is switched off by name, and the
/// servers plugins and apps bring go with plugins and apps. Codex applies it
/// to the thread it opens and keeps none of it: a thread resumed without it
/// has the owner's servers again (design §6.10, tried on Codex 0.179.0).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ThreadConfig {
    mcp_servers: BTreeMap<String, Switch>,
    features: Features,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Switch {
    enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Features {
    plugins: bool,
    apps: bool,
}

impl ThreadConfig {
    /// Every MCP server off: the owner's `servers` by name, plugins and apps
    /// with theirs.
    pub(crate) fn without_mcp(servers: impl IntoIterator<Item = String>) -> Self {
        Self {
            mcp_servers: servers.into_iter().map(|name| (name, Switch { enabled: false })).collect(),
            features: Features { plugins: false, apps: false },
        }
    }

    /// The servers switched off by name, each of which a thread opened with
    /// this override must list as off.
    pub(crate) fn servers_off(&self) -> impl Iterator<Item = &str> {
        self.mcp_servers.keys().map(String::as_str)
    }
}

/// `thread/start`: a new thread in `cwd`, with the thread's own defaults.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadStart {
    pub cwd: PathBuf,
    pub approval_policy: AskForApproval,
    pub approvals_reviewer: ApprovalsReviewer,
    pub sandbox: SandboxMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<ThreadConfig>,
}

impl Call for ThreadStart {
    const METHOD: &'static str = "thread/start";
    type Response = ThreadReply;
}

/// `thread/resume` of a thread by id, without its turns.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadResume {
    pub thread_id: String,
    pub cwd: PathBuf,
    pub approval_policy: AskForApproval,
    pub approvals_reviewer: ApprovalsReviewer,
    pub sandbox: SandboxMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<ThreadConfig>,
    exclude_turns: bool,
}

impl ThreadResume {
    pub(crate) fn new(
        thread_id: String,
        cwd: PathBuf,
        approval_policy: AskForApproval,
        approvals_reviewer: ApprovalsReviewer,
        sandbox: SandboxMode,
        config: Option<ThreadConfig>,
    ) -> Self {
        Self { thread_id, cwd, approval_policy, approvals_reviewer, sandbox, config, exclude_turns: true }
    }
}

impl Call for ThreadResume {
    const METHOD: &'static str = "thread/resume";
    type Response = ThreadReply;
}

/// The thread `thread/start` and `thread/resume` answer with.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct ThreadReply {
    pub thread: Thread,
}

/// `thread/turns/list`: a page of the thread's turns, newest first, at most
/// `limit` of them, each with a summary of its items (`ItemsView::Summary`)
/// that includes the user's message unless `items_view` asks for more.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadTurnsList {
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items_view: Option<ItemsView>,
}

impl Call for ThreadTurnsList {
    const METHOD: &'static str = "thread/turns/list";
    type Response = TurnPage;
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnPage {
    pub data: Vec<Turn>,
    /// Where the next page starts; `None` on the last.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// `config/read`: the owner's config as Codex resolves it for `cwd`, the
/// project layers included, without the layers themselves.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigRead {
    pub cwd: PathBuf,
    include_layers: bool,
}

impl ConfigRead {
    pub(crate) fn at(cwd: PathBuf) -> Self {
        Self { cwd, include_layers: false }
    }
}

impl Call for ConfigRead {
    const METHOD: &'static str = "config/read";
    type Response = ConfigReadReply;
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct ConfigReadReply {
    pub config: OwnerConfig,
}

/// Of the owner's config, only the names of the MCP servers configured.
/// The stable schema does not declare `mcp_servers` (its `Config` takes any
/// other key), but Codex sends it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub(crate) struct OwnerConfig {
    #[serde(default)]
    mcp_servers: BTreeMap<String, Value>,
}

impl OwnerConfig {
    pub(crate) fn mcp_servers(self) -> impl Iterator<Item = String> {
        self.mcp_servers.into_keys()
    }
}

/// `mcpServerStatus/list` for the thread `thread_id`: a page of the MCP
/// servers the thread has, with the state of each in it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpServerStatusList {
    pub thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    detail: McpServerStatusDetail,
}

impl McpServerStatusList {
    /// The page at `cursor`, with the least Codex fetches of each server.
    pub(crate) fn of(thread_id: String, cursor: Option<String>) -> Self {
        Self { thread_id, cursor, detail: McpServerStatusDetail::ToolsAndAuthOnly }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum McpServerStatusDetail {
    ToolsAndAuthOnly,
}

impl Call for McpServerStatusList {
    const METHOD: &'static str = "mcpServerStatus/list";
    type Response = McpServerPage;
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpServerPage {
    pub data: Vec<McpServer>,
    /// Where the next page starts; `None` on the last.
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// One MCP server of a thread: its name and its state there, if Codex says.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpServer {
    pub name: String,
    #[serde(default)]
    pub runtime_status: Option<McpServerState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum McpServerState {
    NotStarted,
    Starting,
    Connected,
    AuthenticationRequired,
    Failed,
    Cancelled,
    /// Off for the thread: Codex neither starts it nor offers its tools.
    Disabled,
    #[serde(other)]
    Unknown,
}

/// `turn/start`: one turn of the thread with the turn's own permissions.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStart {
    pub thread_id: String,
    pub input: Vec<UserInput>,
    pub cwd: PathBuf,
    #[serde(flatten)]
    pub policy: TurnPolicy,
    /// Comes back as the `clientId` of the turn's user message, which finds
    /// the turn again when its receipt was lost.
    pub client_user_message_id: String,
}

impl Call for TurnStart {
    const METHOD: &'static str = "turn/start";
    type Response = TurnStarted;
}

/// What a turn is given; only text, as MiuMiu discloses only text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum UserInput {
    Text { text: String },
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub(crate) struct TurnStarted {
    pub turn: Turn,
}

/// `turn/interrupt`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnInterrupt {
    pub thread_id: String,
    pub turn_id: String,
}

impl Call for TurnInterrupt {
    const METHOD: &'static str = "turn/interrupt";
    type Response = IgnoredAny;
}

/// The answer to a command or file-change approval. There is no
/// `acceptForSession`: MiuMiu holds a consent for the session itself, as
/// Codex's own session cache dies with each attempt's process (R20).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Decision {
    Accept,
    /// Codex goes on with the turn without it.
    Decline,
    /// Codex also interrupts the turn.
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ApprovalAnswer {
    pub decision: Decision,
}

/// The answer to a permissions approval: what is granted, for this turn only.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PermissionsAnswer {
    permissions: PermissionProfile,
    scope: GrantScope,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum GrantScope {
    Turn,
}

impl PermissionsAnswer {
    /// Grants `permissions` (the default profile grants nothing) until the
    /// turn ends.
    pub(crate) fn for_turn(permissions: PermissionProfile) -> Self {
        Self { permissions, scope: GrantScope::Turn }
    }
}

/// Declines an MCP server's elicitation, the only answer the driver gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ElicitationAnswer {
    action: ElicitationAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum ElicitationAction {
    Decline,
}

impl ElicitationAnswer {
    pub(crate) const DECLINE: Self = Self { action: ElicitationAction::Decline };
}

/// Answers a request for user input with no answers, which refuses it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct UserInputAnswer {
    answers: BTreeMap<String, Value>,
}

/// The decision a v1 approval is answered with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewDecision {
    Approved,
    /// Codex goes on with the session without it, told why.
    Denied { rejection: String },
    /// Codex stops until the next input.
    Abort,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct LegacyApprovalAnswer {
    pub decision: ReviewDecision,
}

#[cfg(test)]
pub(super) mod tests;
