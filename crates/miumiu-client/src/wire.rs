use crate::{Entry, Gate, Head, ModelSummary, ProviderSummary, Session, UpdateProjectRequest};
pub use miumiu_core::alignment::{FactClass as MemoryClass, Scope, Tier};
pub use miumiu_core::memory::DistillationState;
use miumiu_core::llm::RouteConfig;
pub use miumiu_core::workspace::ProjectRecord;
use miumiu_core::permission::DriverModes;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub version: String,
    pub api_version: u32,
    pub status: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub runtime_modes: Vec<miumiu_core::permission::RuntimeMode>,
    pub api_version: u32,
    pub process_id: u32,
    pub data_root: String,
    pub workspace_root: String,
    /// Public feature names for panel availability, without configuration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
    pub projects: Vec<Project>,
    pub sessions: Vec<Session>,
    pub providers: Vec<ProviderSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<miumiu_core::mcp::McpConnectionStatus>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<miumiu_core::extensions::SkillPackage>,
    pub models: Vec<ModelSummary>,
    pub chat_route: Option<RouteConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub revision: u64,
    #[serde(flatten)]
    pub project: ProjectRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchProject {
    pub expected_revision: u64,
    pub patch: UpdateProjectRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Revision {
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Expected {
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub driver: plugin_config::HarnessEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub modes: DriverModes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogDiff {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub id: Uuid,
    pub class: MemoryClass,
    pub revision: u64,
    pub tier: Tier,
    pub scope: Scope,
    pub text: String,
    pub forgotten: bool,
    pub revised_at_ms: u64,
    pub sources: Vec<Source>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Source {
    pub session: Uuid,
    pub seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryDetail {
    pub memory: Memory,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Evidence {
    Available(Entry),
    Expired(u64),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryQuery {
    #[serde(default)]
    pub review: bool,
    pub class: Option<MemoryClass>,
    pub after: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryPage {
    pub distillation: DistillationState,
    pub memories: Vec<Memory>,
    pub next: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remember {
    pub scope: Scope,
    pub operation: Uuid,
    pub class: MemoryClass,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfirmMemory {
    pub operation: Uuid,
    pub expected_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Revise {
    pub operation: Uuid,
    pub expected_revision: u64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Forget {
    pub operation: Uuid,
    pub expected_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub before: Option<u64>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Failure {
    pub error: String,
    pub revision: Option<u64>,
}

/// Resume tokens are scoped to a single store and subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub era: String,
    pub cursor: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WatchQuery {
    pub era: Option<String>,
    pub from: Option<u64>,
}

/// A null previous replaces the entire view. Otherwise append after previous.
/// A session cursor is the last visible sequence, never a global commit id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame<T> {
    pub era: String,
    pub cursor: u64,
    pub previous: Option<u64>,
    pub data: T,
}

impl<T> Frame<T> {
    pub fn position(&self) -> Cursor {
        Cursor {
            era: self.era.clone(),
            cursor: self.cursor,
        }
    }
    pub fn is_snapshot(&self) -> bool {
        self.previous.is_none()
    }
}

pub type SessionFrame = Frame<SessionUpdate>;
pub type InboxFrame = Frame<InboxUpdate>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUpdate {
    pub head: Option<Head>,
    pub entries: Vec<Entry>,
    /// Always replaces the previous preview, including on an empty delta.
    pub draft: Option<Draft>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub turn: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxUpdate {
    pub gates: Vec<Gate>,
    pub hints: Hints,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hints {
    pub sessions: u64,
    pub projects: u64,
    pub ui: u64,
    pub memory: u64,
    /// Process-local. Refetch all views on every snapshot.
    pub settings: u64,
}
