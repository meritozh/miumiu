//! Read-only session capabilities. Only names and states cross the wire.
use crate::{
    permission::{exposes, EffectiveMode, InteractionMode},
    session::{AgentsFile, ToolDefinition},
    tool::ToolEffectContract,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolState {
    Callable,
    RefusedByMode,
    Changed,
    Unavailable,
    NextSession,
    HiddenByMode,
    Ungranted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolRow {
    pub name: String,
    pub state: ToolState,
}

/// Providers claim their own names, leaving unclaimed tools in stable name order.
pub struct ToolTable {
    rows: BTreeMap<String, ToolState>,
    plan_ceiling: bool,
    bound: bool,
}

impl ToolTable {
    /// Offers have already been filtered by the session ceiling. None means
    /// the host could not bind this session's workspace or profile.
    pub fn classify(
        frozen: &[ToolDefinition],
        offered: Option<&[(ToolDefinition, ToolEffectContract)]>,
        ceiling: &EffectiveMode,
        mode: &EffectiveMode,
    ) -> Self {
        let mut live: BTreeMap<_, _> = offered
            .unwrap_or_default()
            .iter()
            .map(|offer| (offer.0.name.as_str(), offer))
            .collect();
        let mut rows = BTreeMap::new();
        for definition in frozen {
            let state = match live.remove(definition.name.as_str()) {
                None => ToolState::Unavailable,
                Some((current, _)) if current != definition => ToolState::Changed,
                Some((_, effect)) if !exposes(effect, mode) => ToolState::RefusedByMode,
                Some(_) => ToolState::Callable,
            };
            rows.insert(definition.name.clone(), state);
        }
        rows.extend(
            live.into_keys()
                .map(|name| (name.to_owned(), ToolState::NextSession)),
        );
        Self {
            rows,
            plan_ceiling: ceiling.interaction == InteractionMode::Plan,
            bound: offered.is_some(),
        }
    }

    pub fn take_if_present(&mut self, name: &str) -> Option<ToolState> {
        self.rows.remove(name)
    }

    pub fn take(&mut self, name: &str) -> ToolState {
        self.rows.remove(name).unwrap_or(if self.bound && self.plan_ceiling {
            ToolState::HiddenByMode
        } else {
            ToolState::Unavailable
        })
    }

    pub fn bound(&self) -> bool {
        self.bound
    }

    pub fn rest(self) -> Vec<ToolRow> {
        self.rows
            .into_iter()
            .map(|(name, state)| ToolRow { name, state })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileGrant {
    pub id: String,
    pub revision: u64,
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureRow {
    pub feature: String,
    pub granted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryAccess {
    pub reads: bool,
    pub learns: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCapabilities {
    pub profile: ProfileGrant,
    pub features: Vec<FeatureRow>,
    pub ceiling: EffectiveMode,
    pub mode: EffectiveMode,
    pub memory: MemoryAccess,
    pub agent: AgentCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentCapabilities {
    Builtin(BuiltinCapabilities),
    External { profile: String, configured: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuiltinCapabilities {
    pub bound: bool,
    pub agents_files: Vec<AgentsFile>,
    pub tools: Vec<ToolRow>,
    pub skills: SkillsCapability,
    pub mcp: Vec<McpServerRow>,
    pub ontology: OntologyCapability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsCapability {
    pub instructions: ToolState,
    pub skills: Vec<SkillRow>,
    pub rejected: Vec<RejectedSkill>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRow {
    pub name: String,
    pub source: String,
    pub described: bool,
    pub catalog: CatalogListing,
    pub scripts: Vec<ScriptRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CatalogListing {
    Listed,
    Truncated,
    Omitted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptRow {
    pub name: String,
    pub state: ScriptState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptState {
    NotExecutable,
    Unconfined,
    Tool(ToolState),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SkillRejectReason {
    DuplicateName,
    TooLarge,
    NotRegularFile,
    InvalidName,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectedSkill {
    pub source: String,
    pub reason: SkillRejectReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerRow {
    pub server: String,
    pub connected: bool,
    pub tools: Vec<ToolRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OntologyStatus {
    Connecting,
    Retrying,
    Disabled(OntologyFault),
    Ready(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OntologyCapability {
    Unconfigured,
    Ungranted,
    Connecting,
    Retrying,
    Disabled(OntologyFault),
    Ready(Vec<ToolRow>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OntologyFault {
    SchemaMismatch,
    Conflict,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: "original".into(),
            parameters: Default::default(),
        }
    }

    #[test]
    fn capabilities_compare_definitions_before_applying_the_current_mode() {
        let frozen = [tool("read"), tool("write"), tool("changed"), tool("gone")];
        let read = ToolEffectContract::read_only();
        let write = ToolEffectContract::non_idempotent_write();
        let mut changed = tool("changed");
        changed.description = "different".into();
        let live = [
            (tool("read"), read),
            (tool("write"), write),
            (changed, write),
            (tool("new"), read),
        ];
        let ceiling = EffectiveMode::default();
        let plan = EffectiveMode {
            interaction: InteractionMode::Plan,
            ..ceiling
        };
        let mut table = ToolTable::classify(&frozen, Some(&live), &ceiling, &plan);
        assert!(table.bound());
        assert_eq!(table.take("read"), ToolState::Callable);
        assert_eq!(table.take("write"), ToolState::RefusedByMode);
        assert_eq!(table.take("changed"), ToolState::Changed);
        assert_eq!(table.take("new"), ToolState::NextSession);
        assert_eq!(table.take("absent"), ToolState::Unavailable);
        assert_eq!(
            table.rest(),
            [ToolRow {
                name: "gone".into(),
                state: ToolState::Unavailable
            }]
        );

        let mut limited = ToolTable::classify(&[], Some(&[]), &plan, &plan);
        assert_eq!(limited.take("absent"), ToolState::HiddenByMode);
    }

    #[test]
    fn unbound_host_preserves_all_frozen_names_as_unavailable() {
        let mode = EffectiveMode::default();
        let table = ToolTable::classify(&[tool("write"), tool("read")], None, &mode, &mode);
        assert!(!table.bound());
        assert_eq!(
            table.rest(),
            ["read", "write"].map(|name| ToolRow {
                name: name.into(),
                state: ToolState::Unavailable,
            })
        );
    }
}
