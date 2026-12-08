#[cfg(feature = "feature-work")]
use miumiu_core::{FeatureSnapshot, WorkBinding};
use miumiu_core::WorkId;
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};

pub use miumiu_contracts::work::{
    WorkError, WorkResult, DEFAULT_PAGE_SIZE, MAX_COMMAND_BYTES, MAX_DELIVERABLES, MAX_PAGE_SIZE,
    MAX_ROUND_INPUTS,
};
/// Constructed only by a trusted local input adapter. Never deserialized from
/// a command body or chosen by the model submitting that command.
#[cfg(feature = "feature-work")]
#[derive(Debug, Clone)]
pub struct UserAuthority {
    pub(crate) source: RecordPin,
    pub(crate) features: FeatureSnapshot,
}

#[cfg(feature = "feature-work")]
impl UserAuthority {
    pub(crate) fn from_local_input(source: RecordPin, features: FeatureSnapshot) -> Self {
        Self { source, features }
    }
}

pub use miumiu_contracts::work::{
    CompletionPolicy, DeliveryRequirement, WorkAction, WorkBudget, WorkOrchestration, WorkResource,
};
#[cfg(feature = "feature-work")]
pub(crate) fn orchestration_compiled(mode: WorkOrchestration) -> bool {
    match mode {
        WorkOrchestration::Graph => cfg!(feature = "feature-workflow"),
        WorkOrchestration::Delegate => cfg!(feature = "feature-delegate"),
    }
}
pub use miumiu_contracts::work::{
    InputPurpose, Mandate, Page, RecoveryReason, SpecDraft, WorkPhase, WorkReceipt,
    WorkUserAction,
};
#[derive(Debug, Clone)]
pub enum WorkQuery {
    PendingAttention {
        after: Option<String>,
        limit: usize,
    },
    Get(WorkId),
    /// Bounded scan with a live phase filter. A page can be empty and still
    /// carry a continuation cursor, which is bound to this filter.
    List {
        phase: Option<WorkPhase>,
        after: Option<String>,
        limit: usize,
    },
    Events {
        work_id: WorkId,
        after: u64,
        limit: usize,
    },
    Changes {
        after: u64,
        limit: usize,
    },
    Inputs {
        work_id: WorkId,
        after: u64,
        limit: usize,
    },
    Deliveries {
        work_id: WorkId,
        after: u64,
        limit: usize,
    },
    Cycles {
        work_id: WorkId,
        after: u64,
        limit: usize,
    },
    Attention {
        work_id: WorkId,
        after: u64,
        limit: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum WorkQueryResult {
    Work(super::model::WorkView),
    List(Page<super::model::WorkView>),
    Events(Page<super::model::WorkEvent, u64>),
    Inputs(Page<super::model::WorkInput, u64>),
    Deliveries(Page<super::model::Delivery, u64>),
    Cycles(Page<super::model::WorkCycle, u64>),
    Attention(Page<super::model::Attention, u64>),
}

// These contracts are runtime-only and deliberately have no Deserialize.
#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize)]
pub(crate) enum InternalAction {
    DeliverScheduled {
        due_ms: u64,
        observed_at_ms: u64,
        running_since_ms: u64,
    },
    Assign {
        session_id: String,
        environment_id: Option<String>,
    },
    ReserveRound {
        binding: WorkBinding,
        run_id: String,
        inputs: Vec<u64>,
    },
    DeliverInputs {
        binding: WorkBinding,
        run_id: String,
        history: RecordPin,
    },
    Report {
        binding: WorkBinding,
        run_id: String,
        proposal: ReportDraft,
    },
    FinishRound {
        binding: WorkBinding,
        run_id: String,
        outcome: RoundOutcome,
    },
    RequireRecovery {
        reason: RecoveryReason,
    },
}

pub use miumiu_contracts::work::ArtifactEvidence;
#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportDraft {
    pub report: RecordPin,
    pub processed_inputs: Vec<u64>,
    pub artifacts: Vec<ArtifactEvidence>,
    pub new_sources: Vec<RecordPin>,
    pub next: ReportNext,
}

pub use miumiu_contracts::work::{ChildDecision, ChildEffectObservation};
#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReportNext {
    Continue {
        next_action: String,
    },
    NeedDecision {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<ChildDecision>,
        question: String,
        choices: Vec<String>,
    },
    Deliver,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RoundOutcome {
    Succeeded,
    Interrupted,
    Failed,
    EffectUnknown,
}
