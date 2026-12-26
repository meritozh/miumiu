//! Session coverage and revision identity are independent of the transport.
use super::super::hash;
use crate::harness::{
    driver::{DriverInputKind, DriverModes, DriverTraits, WorkspaceNeed},
    permission::ModeRow,
};
use miumiu_contracts::permission::{RuntimeMode, RuntimeModes};
use plugin_config::{AcpAgentConfig, AcpModes};
use std::path::Path;

pub(super) struct AgentSpec {
    pub id: String,
    pub modes: AcpModes,
    pub model: Option<String>,
    pub traits: DriverTraits,
    entry: String,
}

impl AgentSpec {
    pub fn new(id: String, config: AcpAgentConfig) -> Self {
        let entry = hash(serde_json::to_vec(&("acp-v2", &id, &config)).expect("an ACP entry serializes"));
        let traits = DriverTraits {
            in_process: false,
            observable: false,
            meters_model_calls: false,
            input: DriverInputKind::DisclosedText,
            workspace: WorkspaceNeed::Optional,
            resumes_native_thread: true,
            modes: driver_modes(&config.modes),
            needs_shell: false,
        };
        Self {
            id,
            modes: config.modes,
            model: config.model,
            traits,
            entry,
        }
    }

    pub fn revision(&self, workspace: &Path) -> String {
        hash(serde_json::to_vec(&(&self.entry, workspace)).expect("a workspace serializes"))
    }
}

/// The modes an entry runs: the runtime modes its table maps, or plan alone
/// when it maps none.
fn driver_modes(modes: &AcpModes) -> DriverModes {
    let mapped: Vec<RuntimeMode> = RuntimeMode::ALL
        .into_iter()
        .filter(|runtime| session_mode(modes, ModeRow::Runtime(*runtime)).is_some())
        .collect();
    match mapped.is_empty() {
        true => DriverModes::PlanOnly,
        false => DriverModes::Runtime(RuntimeModes::of(&mapped)),
    }
}

/// The agent's session mode the entry maps `row` to.
pub(super) fn session_mode(modes: &AcpModes, row: ModeRow) -> Option<&str> {
    match row {
        ModeRow::Plan => modes.plan.as_deref(),
        ModeRow::Runtime(RuntimeMode::ApprovalRequired) => modes.approval_required.as_deref(),
        ModeRow::Runtime(RuntimeMode::AutoAcceptEdits) => modes.auto_accept_edits.as_deref(),
        ModeRow::Runtime(RuntimeMode::Auto) => modes.auto.as_deref(),
        ModeRow::Runtime(RuntimeMode::FullAccess) => modes.full_access.as_deref(),
    }
}

/// The narrowest of MiuMiu's rows the entry maps to the agent's session
/// mode `id`; none for a mode the table does not know.
pub(super) fn narrowest_row(modes: &AcpModes, id: &str) -> Option<ModeRow> {
    std::iter::once(ModeRow::Plan)
        .chain(RuntimeMode::ALL.into_iter().map(ModeRow::Runtime))
        .find(|row| session_mode(modes, *row) == Some(id))
}

/// How the config names `row`.
pub(super) fn row_name(row: ModeRow) -> String {
    match row {
        ModeRow::Plan => "plan".into(),
        ModeRow::Runtime(runtime) => serde_json::to_value(runtime)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
    }
}
