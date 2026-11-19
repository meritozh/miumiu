//! Exact source revisions and roles retained across model steps.
use mmdb::{context::RecordPin, native_memory::EraId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
/// Sources are role-tagged, never copies of user messages or tool output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Milestone {
    ToolSucceeded,
    ToolRejected,
    ToolFailed,
    EffectUnknown,
    Progress,
    Finished,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub sequence: u64,
    pub kind: Milestone,
    pub pin: RecordPin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub schema: u32,
    pub revision: u64,
    pub era: EraId,
    pub run_id: String,
    pub session: String,
    pub original: RecordPin,
    /// Set only for a work run that received an authorized execution input.
    pub goal: Option<RecordPin>,
    pub constraints: Vec<RecordPin>,
    /// The confirmed checkpoint contains goal, constraints, progress and next_step.
    /// Its plan is an inference, never execution authority.
    pub checkpoint: Option<RecordPin>,
    #[serde(default)]
    pub selected_sources: Vec<RecordPin>,
    #[serde(default)]
    pub omitted_sources: usize,
    pub recent: Vec<EventRef>,
}

#[derive(Clone)]
pub enum Boundary {
    Start {
        original: RecordPin,
        goal: Option<RecordPin>,
        constraints: Vec<RecordPin>,
    },
    Checkpoint(RecordPin),
    Selection {
        original: RecordPin,
        sources: Vec<RecordPin>,
    },
    Event(EventRef),
}

impl RunSnapshot {
    pub fn source_count(&self) -> usize {
        self.pins().len()
    }
    pub fn pins(&self) -> Vec<RecordPin> {
        std::iter::once(&self.original)
            .chain(self.goal.iter())
            .chain(&self.constraints)
            .chain(self.checkpoint.iter())
            .chain(&self.selected_sources)
            .chain(self.recent.iter().map(|e| &e.pin))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// A derived view of current task facts. Confirmed checkpoint text is read
/// from its native revision on demand, subject to the same revocation checks
/// as the pin manifest. A work mandate is independently authoritative and is
/// never replaced by a checkpoint inference.
#[derive(Serialize)]
pub struct WorkingView {
    pub snapshot: RunSnapshot,
    pub confirmed_checkpoint: Option<super::context::CheckpointSummary>,
}
