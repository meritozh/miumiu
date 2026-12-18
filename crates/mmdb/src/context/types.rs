use crate::{Actor, EraId, RecordState, Scope, TemporalFacts};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use ulid::Ulid;

pub type Properties = BTreeMap<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordKind {
    Type,
    Object,
    Relation,
    History,
    Checkpoint,
    Action,
    Memory,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContextRef {
    pub era: EraId,
    pub owner: String,
    pub kind: RecordKind,
    pub id: Ulid,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordPin {
    pub record: ContextRef,
    pub revision: u64,
}

/// Supplied by the embedding harness, never taken from model-authored content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextAccess {
    pub owner: String,
    pub actor: Actor,
    pub agent: Option<String>,
    pub session: Option<String>,
    pub run: Option<String>,
    #[serde(default)]
    pub parent_run: Option<String>,
    pub scopes: Vec<Scope>,
}

impl ContextAccess {
    pub fn new(owner: impl Into<String>, actor: Actor) -> Self {
        Self {
            owner: owner.into(),
            actor,
            agent: None,
            session: None,
            run: None,
            parent_run: None,
            scopes: vec![Scope::Personal],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub actor: Actor,
    pub agent: Option<String>,
    pub session: Option<String>,
    pub run: Option<String>,
    #[serde(default)]
    pub parent_run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PropertyType {
    Text,
    Boolean,
    Integer,
    Number,
    Timestamp,
    Reference { target_type: Option<ContextRef> },
    List { element: Box<PropertyType> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyDefinition {
    pub value_type: PropertyType,
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TypeKind {
    Object,
    Relation {
        from_types: Vec<ContextRef>,
        to_types: Vec<ContextRef>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeDefinition {
    pub name: String,
    pub scope: Scope,
    pub kind: TypeKind,
    pub properties: BTreeMap<String, PropertyDefinition>,
}

impl TypeDefinition {
    /// An optional starting schema, registered and versioned through `define_type`
    /// exactly like application-defined types. Creating a handle does not write it.
    pub fn note(scope: Scope) -> Self {
        Self {
            name: "mmdb.note".into(),
            scope,
            kind: TypeKind::Object,
            properties: BTreeMap::from([
                (
                    "title".into(),
                    PropertyDefinition {
                        value_type: PropertyType::Text,
                        required: false,
                    },
                ),
                (
                    "text".into(),
                    PropertyDefinition {
                        value_type: PropertyType::Text,
                        required: true,
                    },
                ),
            ]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InformationKind {
    Observation,
    Inference,
    Instruction,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObjectInput {
    pub type_pin: RecordPin,
    pub scope: Scope,
    pub properties: Properties,
    pub sources: Vec<RecordPin>,
    pub information: InformationKind,
    pub temporal: TemporalFacts,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationInput {
    pub type_pin: RecordPin,
    pub scope: Scope,
    pub from: ContextRef,
    pub to: ContextRef,
    pub properties: Properties,
    pub sources: Vec<RecordPin>,
    pub information: InformationKind,
    pub temporal: TemporalFacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Succeeded,
    RejectedBeforeDispatch,
    FailedNoEffect,
    EffectUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryKind {
    UserMessage,
    AssistantMessage,
    AssistantStarted {
        message_id: String,
    },
    AssistantFragment {
        message_id: String,
        ordinal: u64,
    },
    AssistantTerminal {
        message_id: String,
        status: MessageStatus,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        /// The assistant aggregate containing this call's arguments, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
    },
    ToolResult {
        call_id: String,
        outcome: ToolOutcome,
    },
    Notice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageState {
    pub next_fragment: u64,
    pub terminal: Option<MessageStatus>,
    /// A withdrawn fragment also invalidates aggregate copies of the message.
    #[serde(default)]
    pub unavailable: bool,
}

/// What started a conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    /// A human message to a root chat run.
    Chat,
    /// A model turn the harness started for a child run, such as a graph agent node.
    Agent,
    /// The execution input of a Work round.
    Work,
    /// A task a Work round delegated to its child run.
    Delegated,
    /// A direct tool invocation outside any model turn.
    Tool,
    /// A change to how the session is viewed: clearing it or a turn's disposition.
    Control,
    /// A standalone record outside any model turn: a receipt, a notice, saved content.
    Notice,
}

/// How a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// Model usage a turn consumed, as its writer accounted it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

/// The longest error text a turn outcome keeps.
pub const MAX_TURN_ERROR_BYTES: usize = 4096;

/// A closed turn's final status. Once a turn closes, this is the only place its
/// status, error, usage and duration are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub status: TurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl TurnOutcome {
    pub fn new(status: TurnStatus) -> Self {
        Self {
            status,
            error: None,
            usage: None,
            elapsed_ms: None,
        }
    }
}

/// A history record's place in its conversation turn. A turn belongs to one run
/// in one session; several runs may hold open turns in a session at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mark", rename_all = "snake_case")]
pub enum TurnMark {
    /// Belongs to the open turn of the writing run, or else of its parent run.
    Continue,
    /// Opens the writing run's turn. A run opens at most one turn per session.
    Open { kind: TurnKind },
    /// Closes the writing run's open turn.
    Close { outcome: TurnOutcome },
    /// A record that is a whole turn by itself. Its writer must hold no open turn
    /// in the session; it may have no run, and it leaves no turn summary.
    Once { kind: TurnKind, outcome: TurnOutcome },
}

impl TurnMark {
    /// A standalone record that completed.
    pub fn once(kind: TurnKind) -> Self {
        Self::Once {
            kind,
            outcome: TurnOutcome::new(TurnStatus::Completed),
        }
    }
}

/// Where a session's history stands. Only an active session takes new records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionState {
    Active,
    /// Its originals were deleted after it sat idle. Record headers and source
    /// edges remain, so records that depend on it stay available.
    Expired { at_ms: i64 },
    /// The owner withdrew it: its records are unavailable in every view.
    Purged { at_ms: i64 },
}

impl std::fmt::Display for SessionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Active => "active",
            Self::Expired { .. } => "expired",
            Self::Purged { .. } => "purged",
        })
    }
}

/// Whether sweeping an expired or purged session has deleted all its payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepProgress {
    Done,
    More,
}

/// A turn that has opened and not yet closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTurn {
    pub session: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub kind: TurnKind,
    pub opened_sequence: u64,
}

/// A turn that opened and closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSummary {
    pub session: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run: Option<String>,
    pub kind: TurnKind,
    pub outcome: TurnOutcome,
    pub opened_sequence: u64,
    pub closed_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TurnState {
    Open(OpenTurn),
    Closed(TurnSummary),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCursor {
    pub session: String,
    pub run: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTurnPage {
    pub turns: Vec<OpenTurn>,
    pub next: Option<TurnCursor>,
}

/// One tool call recorded in a turn, with its result once there is one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCall {
    pub call_id: String,
    pub call: RecordHeader,
    pub result: Option<RecordHeader>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCallPage {
    pub calls: Vec<TurnCall>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryInput {
    /// Availability dependencies for material copied into this original (for
    /// example, a model request containing recalled records).
    #[serde(default)]
    pub sources: Vec<RecordPin>,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    pub event_id: String,
    pub scope: Scope,
    pub kind: HistoryKind,
    pub turn: TurnMark,
    pub media_type: String,
    pub occurred_at_ms: i64,
    /// Last committed sequence; zero denotes an empty session. None appends
    /// after the current head while still serializing sequence allocation.
    pub expected_sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    pub event_id: String,
    pub sequence: u64,
    pub kind: HistoryKind,
    pub turn: TurnMark,
    /// The run whose turn this record belongs to; none for a run-less `Once`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_run: Option<String>,
    pub media_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoints {
    pub from: ContextRef,
    pub to: ContextRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadDescriptor {
    pub revision: u64,
    pub bytes: u64,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordHeader {
    pub pin: RecordPin,
    pub scope: Scope,
    pub state: RecordState,
    pub type_pin: Option<RecordPin>,
    pub sources: Vec<RecordPin>,
    pub provenance: Provenance,
    pub information: InformationKind,
    pub temporal: TemporalFacts,
    pub recorded_at_ms: i64,
    pub payload: PayloadDescriptor,
    pub endpoints: Option<Endpoints>,
    pub history: Option<HistoryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointMetadata>,
}

impl RecordHeader {
    pub fn topic_id(&self) -> Option<&str> {
        self.history
            .as_ref()
            .and_then(|h| h.topic_id.as_deref())
            .or_else(|| self.checkpoint.as_ref().and_then(|c| c.scope.topic_id()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RecordBody {
    Type(TypeDefinition),
    Object(Properties),
    Relation(Properties),
    /// Raw history bytes are read separately with a bounded payload request.
    History(HistoryEntry),
    Checkpoint(Value),
    Action(ActionDefinition),
    Memory(MemoryBody),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointScope {
    #[default]
    Session,
    Run,
    Topic {
        topic_id: String,
    },
}

impl CheckpointScope {
    pub fn topic_id(&self) -> Option<&str> {
        match self {
            Self::Topic { topic_id } => Some(topic_id.as_str()),
            Self::Session | Self::Run => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointMetadata {
    #[serde(default)]
    pub scope: CheckpointScope,
    pub session: String,
    pub run: String,
    pub window: u64,
    pub history_sequence: u64,
    pub previous: Option<RecordPin>,
    pub availability_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckpointInput {
    #[serde(default)]
    pub scope: CheckpointScope,
    pub session: String,
    pub run: String,
    pub history_sequence: u64,
    pub expected_previous: Option<RecordPin>,
    /// Epoch captured before assembling/generating the summary.
    pub expected_availability_epoch: u64,
    pub sources: Vec<RecordPin>,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextRecord {
    pub header: RecordHeader,
    pub current_state: RecordState,
    pub body: RecordBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteReceipt {
    pub pin: RecordPin,
    pub history_sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayloadPage {
    pub bytes: Vec<u8>,
    pub next_offset: Option<u64>,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypePage {
    pub definitions: Vec<(RecordPin, TypeDefinition)>,
    pub next: Option<ContextRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub entries: Vec<RecordHeader>,
    pub next_sequence: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationDirection {
    Incoming,
    Outgoing,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationCursor {
    pub(crate) query_digest: [u8; 32],
    pub(crate) key: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationQuery {
    pub endpoint: ContextRef,
    pub direction: RelationDirection,
    pub type_filter: Option<ContextRef>,
    pub valid_at_ms: Option<i64>,
    pub cursor: Option<RelationCursor>,
    pub max_edges: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationPage {
    pub relations: Vec<ContextRecord>,
    pub cursor: Option<RelationCursor>,
    pub edges_examined: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearchCursor {
    pub(super) query_digest: [u8; 32],
    pub(super) key: Vec<u8>,
    pub(super) offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub text: String,
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<String>,
    pub cursor: Option<HistorySearchCursor>,
    pub max_events: usize,
    pub max_bytes: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMatch {
    pub header: RecordHeader,
    pub byte_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySearch {
    pub matches: Vec<HistoryMatch>,
    pub cursor: Option<HistorySearchCursor>,
    pub bytes_examined: usize,
    pub events_examined: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredReceipt {
    pub digest: [u8; 32],
    pub receipt: WriteReceipt,
}

/// Business semantics only. The harness owns tool bindings and authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionDefinition {
    pub name: String,
    pub description: String,
    pub scope: Scope,
    pub target_type: RecordPin,
    pub inputs: BTreeMap<String, PropertyDefinition>,
    pub preconditions: Vec<ActionCondition>,
    pub sources: Vec<RecordPin>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionCondition {
    Equals { property: String, value: Value },
    Exists { property: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionOffer {
    pub pin: RecordPin,
    pub definition: ActionDefinition,
    pub preconditions_met: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionPage {
    pub actions: Vec<ActionOffer>,
    pub next: Option<ContextRef>,
}

/// Owner-scoped session catalog for trusted harness recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySessionPage {
    pub sessions: Vec<String>,
    pub next: Option<String>,
}

/// What a memory is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryClass {
    /// About the owner: injected into every chat.
    Personal,
    /// About the world: recalled when it matches the conversation.
    Knowledge,
}

/// Who wrote a memory revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOrigin {
    Distilled,
    Owner,
}

/// What one memory revision says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBody {
    pub class: MemoryClass,
    pub text: String,
    pub origin: MemoryOrigin,
}

/// A memory revision to write: what it says and the history records it came
/// from (none for one the owner wrote).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryInput {
    pub body: MemoryBody,
    pub sources: Vec<RecordPin>,
}

/// What has become of a history record a memory came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Available,
    /// Its session expired: the record stands, its text is gone.
    Expired,
    Purged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySource {
    pub pin: RecordPin,
    pub session: String,
    pub sequence: u64,
    pub state: SourceState,
}

/// A memory at its latest revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub pin: RecordPin,
    /// `Active`, or `Retired` once forgotten.
    pub state: RecordState,
    pub body: MemoryBody,
    pub recorded_at_ms: i64,
    pub sources: Vec<MemorySource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCursor {
    pub(super) key: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPage {
    pub memories: Vec<MemoryRecord>,
    pub next: Option<MemoryCursor>,
}
