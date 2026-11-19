use miumiu_core::{FeatureSnapshot, WorkBinding, WorkId};
use mmdb::context::RecordPin;
use mmdb::native_memory::OperationId;
use serde::{Deserialize, Serialize};

pub use miumiu_contracts::work::{
    WorkError, WorkResult, DEFAULT_PAGE_SIZE, MAX_COMMAND_BYTES, MAX_DELIVERABLES, MAX_PAGE_SIZE,
    MAX_ROUND_INPUTS,
};
/// Constructed only by a trusted local input adapter. Never deserialized from
/// a command body or chosen by the model submitting that command.
#[derive(Debug, Clone)]
pub struct UserAuthority {
    pub(crate) source: RecordPin,
    pub(crate) features: FeatureSnapshot,
}

impl UserAuthority {
    pub(crate) fn from_local_input(source: RecordPin, features: FeatureSnapshot) -> Self {
        Self { source, features }
    }
}

pub use miumiu_contracts::work::{
    CompletionPolicy, DeliveryRequirement, WorkAction, WorkBudget, WorkOrchestration, WorkResource,
};
pub(crate) fn orchestration_compiled(mode: WorkOrchestration) -> bool {
    match mode {
        WorkOrchestration::Graph => cfg!(feature = "feature-workflow"),
        WorkOrchestration::Delegate => cfg!(feature = "feature-delegate"),
    }
}
pub use miumiu_contracts::work::{
    CreateWork, InputPurpose, Mandate, Page, RecoveryReason, SpecDraft, UserAction, WorkCommand,
    WorkPhase, WorkReceipt,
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
#[derive(Debug, Clone, Serialize)]
pub(crate) struct InternalCommand {
    pub operation_id: OperationId,
    pub work_id: WorkId,
    pub expected_revision: u64,
    pub action: InternalAction,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) enum InternalAction {
    RetireUnclaimed {
        binding: WorkBinding,
        run_id: String,
    },
    RecoverUnstarted {
        prior: WorkBinding,
        session_id: String,
        environment_id: Option<String>,
    },
    ParkRecoveredChild {
        binding: WorkBinding,
        run_id: String,
        child: super::model::ChildCheckpoint,
    },
    RecoverContinuation {
        prior: WorkBinding,
        run_id: String,
        next_action: RecordPin,
        session_id: String,
        environment_id: Option<String>,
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
    ResolveRecovery {
        /// The runtime owns reconciliation of the whole reason. In particular,
        /// UnknownEffects may be cleared only after every owning effect is
        /// reconciled, never merely because one effect produced a receipt.
        reason: RecoveryReason,
        evidence: RecordPin,
    },
}

pub use miumiu_contracts::work::ArtifactEvidence;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportDraft {
    pub report: RecordPin,
    pub processed_inputs: Vec<u64>,
    pub artifacts: Vec<ArtifactEvidence>,
    pub new_sources: Vec<RecordPin>,
    pub next: ReportNext,
}

pub use miumiu_contracts::work::{ChildDecision, ChildEffectObservation};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReportNext {
    Continue {
        next_action: RecordPin,
    },
    NeedDecision {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<ChildDecision>,
        question: RecordPin,
        choices: Vec<RecordPin>,
    },
    Deliver,
    NeedsRecovery {
        reason: RecoveryReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RoundOutcome {
    Succeeded,
    Interrupted,
    Failed,
    EffectUnknown,
}
