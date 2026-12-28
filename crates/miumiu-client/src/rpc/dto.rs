//! Data with a stable binary representation. Reuse domain types only where
//! their serialization is positional and independent of the JSON view.
use miumiu_core::{
    extensions::SkillPackage,
    llm::{Capabilities, Cost, ProviderId, ReasoningEffort},
    mcp::McpConnectionStatus,
    model::{KeySource, ModelSource},
    permission::{EffectiveMode, RuntimeMode},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Open JSON, including tool arguments/schemas inside entry content.
/// Check UTF-8 on both sides. Only the owner of the schema parses the JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawJson(pub Vec<u8>);

impl Serialize for RawJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(std::str::from_utf8(&self.0).map_err(serde::ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for RawJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|s| Self(s.into_bytes()))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Language {
    System,
    Zh,
    En,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SetupStatus {
    pub data_root: String,
    pub needs_setup: bool,
    pub appearance: String,
    pub language: Language,
    pub setup_providers: Vec<crate::SetupProviderOption>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Bootstrap {
    pub runtime_modes: Vec<RuntimeMode>,
    pub process_id: u32,
    pub data_root: String,
    pub workspace_root: String,
    pub features: Vec<String>,
    pub projects: Vec<Project>,
    pub sessions: Vec<Session>,
    pub providers: Vec<crate::ProviderSummary>,
    pub mcp: Vec<McpConnectionStatus>,
    pub skills: Vec<SkillPackage>,
    pub models: Vec<Model>,
    pub chat_route: Option<Route>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Ordered primary route and its fallbacks, without recursive wire decoding.
#[derive(Debug, Serialize, Deserialize)]
pub struct Route {
    pub primary: ModelRoute,
    pub fallbacks: Vec<ModelRoute>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub provider: ProviderId,
    pub name: String,
    pub family: Option<String>,
    pub context: u32,
    pub output: u32,
    pub input: Option<u32>,
    pub capabilities: Capabilities,
    pub cost: Option<Cost>,
    pub source: ModelSource,
    pub selectable: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProviderSettings {
    pub id: String,
    pub label: String,
    pub uses_subscription: bool,
    pub default_base_url: String,
    pub default_model: String,
    pub base_url: Option<String>,
    pub has_api_key: bool,
    pub api_key_masked: Option<String>,
    pub enabled: bool,
    pub authenticated: bool,
    pub key_source: KeySource,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Settings {
    pub appearance: String,
    pub language: Language,
    pub keymap: Option<RawJson>,
    pub workspace_root: String,
    pub chat_route: Option<Route>,
    pub providers: Vec<ProviderSettings>,
    pub data_root: String,
}

#[derive(Default, Serialize, Deserialize)]
pub struct ProviderPatch {
    pub api_key: Option<String>,
    pub clear_api_key: bool,
    pub base_url: Option<Option<String>>,
    pub enabled: Option<bool>,
}

/// Outer None leaves a setting unchanged. Some(None) clears it.
#[derive(Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    pub appearance: Option<String>,
    pub language: Option<Language>,
    pub keymap: Option<Option<RawJson>>,
    pub workspace_root: Option<Option<String>>,
    pub chat_route: Option<ModelRoute>,
    pub providers: BTreeMap<String, ProviderPatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub driver: Driver,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Driver {
    Codex(Launch),
    Claude(Launch),
    Antigravity(Launch, AcpModes),
    Grok(Launch, AcpModes),
    Acp {
        command: String,
        args: Vec<String>,
        env: Vec<String>,
        model: Option<String>,
        modes: AcpModes,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Launch {
    pub command: Option<String>,
    pub env: Vec<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcpModes {
    pub plan: Option<String>,
    pub approval_required: Option<String>,
    pub auto_accept_edits: Option<String>,
    pub auto: Option<String>,
    pub full_access: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub modes: DriverModes,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum DriverModes {
    PlanOnly,
    Runtime(Vec<RuntimeMode>),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Project {
    pub revision: u64,
    pub id: String,
    pub name: String,
    pub workspace_root: Option<String>,
    pub instructions: Option<String>,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ProjectPatch {
    pub name: Option<String>,
    pub workspace_root: Option<Option<String>>,
    pub instructions: Option<Option<String>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Open {
    pub fork: Option<crate::ForkRequest>,
    pub options: Option<Options>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Options {
    pub project_id: Option<String>,
    pub agent: Agent,
    pub mode: crate::Mode,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub enum Agent {
    #[default]
    Builtin,
    Pinned {
        provider: ProviderId,
        model: String,
    },
    External {
        profile: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub head: crate::Head,
    pub root: Uuid,
    pub title: Option<String>,
    pub mode: EffectiveMode,
    pub through: u64,
    pub last_turn: u64,
    pub state: Option<crate::TurnState>,
    pub pending: Vec<Uuid>,
    pub last_activity_ms: u64,
    pub expired_at_ms: Option<u64>,
    pub recovery_blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Input {
    pub receipt_id: Uuid,
    pub parts: Vec<InputPart>,
    pub reply_to: Option<u64>,
    pub when_busy: crate::WhenBusy,
    pub self_contained: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum InputPart {
    Text(String),
    Image(Vec<u8>),
    File { name: String, path: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Receipt {
    Pending,
    Accepted { seq: u64 },
    Withdrawn,
    Tombstone,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ModeChange {
    Applied,
    NeedsBranch { mode: EffectiveMode },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum GateCommand {
    Answer {
        revision: u64,
        answer: crate::Answer,
    },
    Resolve {
        evidence: String,
        resolution: crate::Resolution,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Ask {
    Approval { call: Uuid, description: String },
    Question { text: String },
    ConfirmEffect { call: Uuid, claim: String },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Gate {
    pub id: Uuid,
    pub root: Uuid,
    pub session: Uuid,
    pub turn: u64,
    pub revision: u64,
    pub ask: Ask,
    pub closed: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    pub seq: u64,
    pub turn: u64,
    pub at_ms: u64,
    pub content: RawJson,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Evidence {
    Available(Entry),
    Expired(u64),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionUpdate {
    pub head: Option<crate::Head>,
    pub entries: Vec<Entry>,
    pub draft: Option<crate::Draft>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InboxUpdate {
    pub gates: Vec<Gate>,
    pub hints: crate::Hints,
}
