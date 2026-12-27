//! Session coverage and revision identity are independent of the transport.
use super::super::{hash, Stamp};
use crate::harness::{
    driver::{DriverInputKind, DriverModes, DriverTraits, WorkspaceNeed},
    permission::ModeRow,
};
use acp_core::{schema as v2, PermissionMode};
use miumiu_contracts::permission::{RuntimeMode, RuntimeModes};
use plugin_config::{AcpModes, HarnessEntry};
use std::{os::unix::fs::MetadataExt, path::Path};

pub(super) enum ModeHold {
    Launch(fn(ModeRow) -> PermissionMode),
    Session(AcpModes),
}

impl ModeHold {
    pub fn table(&self) -> Option<&AcpModes> {
        match self {
            Self::Launch(_) => None,
            Self::Session(modes) => Some(modes),
        }
    }

    pub fn permission(&self, row: ModeRow) -> PermissionMode {
        match self {
            Self::Launch(map) => map(row),
            Self::Session(_) => PermissionMode::Ask,
        }
    }
}

/// Metadata extensions may report totals for this attempt or the entire session.
pub(super) type UsageReader = fn(&v2::Meta, bool) -> Option<(u64, u64)>;

pub(super) struct AgentSpec {
    pub id: String,
    pub hold: ModeHold,
    pub session_model: Option<String>,
    pub traits: DriverTraits,
    pub work_rounds: bool,
    pub fresh_plan: bool,
    pub usage: Option<UsageReader>,
    entry: String,
}

impl AgentSpec {
    pub fn new(id: &str, config: &HarnessEntry, hold: ModeHold) -> Self {
        let entry = hash(serde_json::to_vec(&("acp-v2", id, config)).expect("an ACP entry serializes"));
        let traits = DriverTraits {
            in_process: false,
            observable: false,
            meters_model_calls: false,
            input: DriverInputKind::DisclosedText,
            workspace: WorkspaceNeed::Directory,
            resumes_native_thread: true,
            modes: hold
                .table()
                .map(driver_modes)
                .unwrap_or(DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL))),
            needs_shell: false,
        };
        Self {
            id: id.to_owned(),
            hold,
            session_model: None,
            traits,
            entry,
            work_rounds: false,
            fresh_plan: false,
            usage: None,
        }
    }

    pub fn revision(&self, workspace: &Path, executable: &Stamp) -> anyhow::Result<String> {
        // Chat uses a live directory. Editing its contents keeps the binding,
        // but replacing the directory at the same path must invalidate it.
        let dir = workspace.metadata()?;
        let identity = (workspace, dir.dev(), dir.ino());
        Ok(hash(serde_json::to_vec(&(&self.entry, identity, executable))?))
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
