//! Harness selection, capabilities and versioned profile descriptions.
use crate::llm::RouteConfig;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DelegateGrant {
    pub profile: String,
    pub task: String,
    #[serde(default)]
    pub fork: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    pub provider: String,
    pub model: String,
}

impl ModelBinding {
    pub fn route(&self) -> RouteConfig {
        RouteConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            fallback: None,
            reasoning_effort: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessProfile {
    pub id: String,
    pub revision: u64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub approve_writes: bool,
    #[serde(default)]
    pub model: Option<ModelBinding>,
    /// None inherits the current authorized tools. An explicit empty set grants none.
    #[serde(default)]
    pub tools: Option<BTreeSet<String>>,
    #[serde(default)]
    pub model_call_limit: Option<std::num::NonZeroUsize>,
    #[serde(default)]
    pub token_limit: Option<std::num::NonZeroU64>,
}

pub const BUILTIN: &str = "builtin";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSelection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegate: Option<DelegateGrant>,
    pub fixed: Option<String>,
    pub preference: Option<String>,
    pub read_only: bool,
    pub approve_writes: bool,
    pub disclose_history: bool,
    pub disclose_preferences: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preference_sources: Vec<mmdb::context::RecordPin>,
    pub workspace: Option<PathBuf>,
}

impl HarnessSelection {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub read_only: bool,
    pub controlled_writes: bool,
    pub interrupt: bool,
    pub native_resume: bool,
    pub hard_model_budget: bool,
    pub pinned_git_reads: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    #[serde(default)]
    pub capabilities: Capabilities,
    #[serde(default)]
    pub checkout_revision: Option<String>,
    #[serde(default)]
    pub model: Option<ModelBinding>,
    #[serde(default)]
    pub profile: Option<HarnessProfile>,
    pub profile_id: String,
    pub version: String,
    pub profile_rev: String,
    pub available: bool,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub probed_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub policy_version: u32,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub advice: Option<serde_json::Value>,
    pub selected: Option<String>,
    pub reason: String,
    pub candidates: Vec<Candidate>,
    pub workspace: Option<PathBuf>,
    pub profile_rev: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Probe {
    pub available: bool,
    pub version: String,
    pub reason: Option<String>,
    pub profile_rev: String,
    pub checkout_rev: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeBinding {
    pub thread_id: String,
    pub turn_id: String,
    pub profile_rev: String,
    pub storage_id: String,
}

pub struct ExternalStart {
    pub run_id: String,
    pub attempt_id: String,
    pub fence: u64,
    pub profile_rev: String,
    pub workspace: PathBuf,
    pub prompt: String,
    pub resume: Option<NativeBinding>,
}

pub enum ExternalEvent {
    Evidence {
        path: String,
        commit: String,
        blob: String,
        offset: u64,
        text: String,
        ack: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    },
    Accepted {
        binding: NativeBinding,
    },
    Progress {
        text: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
}

#[derive(Debug, Clone)]
pub enum ExternalOutcome {
    Completed {
        text: String,
        binding: NativeBinding,
    },
    Failed {
        reason: String,
    },
    NotStarted {
        reason: String,
    },
    Cancelled,
    NeedsReconciliation {
        reason: String,
    },
}

pub enum ExternalObservation {
    Active,
    Finished(ExternalOutcome),
    Unknown,
}
