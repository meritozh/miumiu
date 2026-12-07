//! Durable host facts. Native locators and the granted scope are private to
//! the daemon; client projections choose the facts they can disclose.
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use miumiu_contracts::agent_event::AttemptKey;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    Dispatching,
    Running,
    Stopping,
    NeedsReconciliation,
    Settled,
    Failed,
    Cancelled,
}

impl AttemptPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Settled | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub schema_version: u32,
    pub key: AttemptKey,
    pub session_id: String,
    pub previous: Option<AttemptKey>,
    pub work: Option<miumiu_core::WorkBinding>,
    pub work_report_applicable: Option<bool>,
    pub phase: AttemptPhase,
    pub decision: Value,
    pub scope: Value,
    pub native: Option<Value>,
    #[serde(default)]
    pub acknowledged: bool,
    pub control_revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub report: Option<Value>,
    pub artifacts: Vec<ArtifactRef>,
    pub pending_actions: Vec<String>,
    #[serde(default)]
    pub completed_effects: u64,
    #[serde(default)]
    pub recent_effects: Vec<EffectReceipt>,
    pub approvals: Vec<Approval>,
    pub handoff: Option<Handoff>,
    pub stop_requested: bool,
    #[serde(default)]
    pub(crate) model_calls: u64,
    #[serde(default = "default_model_tokens")]
    pub(crate) model_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) open_model_requests: u64,
}

fn default_model_tokens() -> Option<u64> {
    Some(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    #[serde(default)]
    pub profile_revision: Option<String>,
    pub profile_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactRef {
    pub key: AttemptKey,
    pub id: String,
    pub revision: u64,
    pub digest: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub schema_version: u32,
    pub run_id: String,
    pub session_id: String,
    pub parent_run_id: Option<String>,
    pub current: Option<AttemptRecord>,
    pub blocked: Option<Value>,
    pub last_cursor: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptEvent {
    pub schema_version: u32,
    pub kind: String,
    pub session_id: String,
    pub run_id: String,
    pub key: Option<AttemptKey>,
    pub source_event_id: Option<String>,
    pub cursor: u64,
    pub at_ms: i64,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPhase {
    Pending,
    Approved,
    Denied,
    Released,
    Invalidated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Approval {
    pub approval_id: String,
    pub action_digest: String,
    pub description: String,
    pub expires_at_ms: i64,
    pub phase: ApprovalPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlCommand {
    pub command_id: String,
    pub control_revision: u64,
    pub action: ControlAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAction {
    Cancel,
    Approve {
        approval_id: String,
        action_digest: String,
    },
    Deny {
        approval_id: String,
        action_digest: String,
    },
    Handoff {
        profile_id: String,
        reason: String,
    },
    Reconcile {
        outcome: AttemptPhase,
        evidence: String,
        actor: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlStatus {
    Accepted,
    AlreadyResolved,
    StaleFence,
    ScopeChanged,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlReceipt {
    pub command_id: String,
    pub key: AttemptKey,
    pub status: ControlStatus,
    pub control_revision: u64,
    pub phase: AttemptPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub action_id: String,
    pub outcome: String,
    pub at_ms: i64,
}

impl AttemptRecord {
    pub(super) fn note_effect(&mut self, id: &str, outcome: &str) -> anyhow::Result<()> {
        self.completed_effects = self
            .completed_effects
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("action receipt count exhausted"))?;
        if self.recent_effects.len() == 32 {
            self.recent_effects.remove(0);
        }
        self.recent_effects.push(EffectReceipt {
            action_id: id.into(),
            outcome: outcome.into(),
            at_ms: super::now(),
        });
        Ok(())
    }

    pub(super) fn invalidate_approvals(&mut self) {
        for approval in &mut self.approvals {
            if matches!(
                approval.phase,
                ApprovalPhase::Pending | ApprovalPhase::Approved
            ) {
                approval.phase = ApprovalPhase::Invalidated;
            }
        }
    }
}
