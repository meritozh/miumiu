use miumiu_core::{FeatureSnapshot, WorkBinding, WorkId};
use mmdb::context::RecordPin;
use mmdb::native_memory::OperationId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::PathBuf;

pub const DEFAULT_PAGE_SIZE: usize = 50;
pub const MAX_PAGE_SIZE: usize = 200;
pub const MAX_ROUND_INPUTS: usize = 32;
pub const MAX_DELIVERABLES: usize = 16;
pub const MAX_COMMAND_BYTES: usize = 128 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WorkError {
    #[error("work or referenced work record was not found")]
    NotFound,
    #[error("{0}")]
    Rejected(String),
    #[error("feature_unavailable: orchestration/work")]
    FeatureUnavailable,
    #[error("work revision conflict: expected {expected}, found {actual}")]
    RevisionConflict { expected: u64, actual: u64 },
    #[error("operation identity was reused with different content")]
    IdempotencyConflict,
    #[error("source is unavailable: {0}")]
    SourceUnavailable(#[source] mmdb::context::ContextError),
    #[error("the command is not authorized")]
    Unauthorized,
    #[error("work budget exhausted")]
    BudgetExhausted,
    #[error("work usage requires reconciliation")]
    UsageUncertain,
    #[error("the execution binding is no longer current")]
    StaleExecution,
    #[error("invalid work command: {0}")]
    Invalid(&'static str),
    #[error("work is blocked: {0}")]
    Blocked(&'static str),
    #[error("work request exceeds its bounded limit")]
    LimitExceeded,
    #[error("work schema {0} is unsupported")]
    UnsupportedSchema(u64),
    #[error("work state is inconsistent: {0}")]
    Corrupt(String),
    #[error("work storage failed: {0}")]
    Storage(#[source] mmdb::core::Error),
    #[error("work commit result is unknown for {operation}; retry the same operation")]
    CommitUnknown { operation: OperationId },
    #[error("work storage is busy; retry the same operation")]
    Busy,
    #[error("work data cannot be encoded: {0}")]
    Encoding(#[from] serde_json::Error),
}

pub type WorkResult<T> = Result<T, WorkError>;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionPolicy {
    HumanReview,
    OnDelivery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRequirement {
    pub key: String,
    pub description: RecordPin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkResource {
    Directory { path: PathBuf, writable: bool },
    WebOrigin { origin: String },
    WorkArtifacts,
    CodingProject(super::CodingProject),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkAction {
    Read,
    SaveArtifact,
    ModifyFiles,
    ExecuteShell,
    Publish,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBudget {
    pub max_model_calls: Option<u64>,
    pub max_tokens: Option<u64>,
    pub max_active_ms: Option<u64>,
}

impl WorkBudget {
    pub(crate) fn inherit(&mut self, defaults: &Self) {
        self.max_model_calls = self.max_model_calls.or(defaults.max_model_calls);
        self.max_tokens = self.max_tokens.or(defaults.max_tokens);
        self.max_active_ms = self.max_active_ms.or(defaults.max_active_ms);
    }
}

pub use miumiu_core::work::WorkOrchestration;
pub(crate) fn orchestration_compiled(mode: WorkOrchestration) -> bool {
    match mode {
        WorkOrchestration::Graph => cfg!(feature = "feature-workflow"),
        WorkOrchestration::Delegate => cfg!(feature = "feature-delegate"),
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mandate {
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub orchestration: BTreeSet<WorkOrchestration>,
    pub resources: Vec<WorkResource>,
    pub actions: BTreeSet<WorkAction>,
    pub features: FeatureSnapshot,
    pub budget: WorkBudget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecDraft {
    #[serde(
        default,
        skip_serializing_if = "crate::harness::HarnessSelection::is_default"
    )]
    pub harness: crate::harness::HarnessSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<super::GoalPlan>,
    pub goal: RecordPin,
    pub constraints: Vec<RecordPin>,
    pub requirements: Vec<DeliveryRequirement>,
    pub completion: CompletionPolicy,
    pub mandate: Mandate,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateWork {
    pub operation_id: OperationId,
    pub spec: SpecDraft,
    pub related_work: Option<WorkId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputPurpose {
    Instruction,
    Material,
    Answer,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkCommand {
    pub operation_id: OperationId,
    pub work_id: WorkId,
    pub expected_revision: u64,
    pub action: UserAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UserAction {
    ReviewPlan {
        approved: bool,
    },
    DeliverScheduled {
        due_ms: u64,
        observed_at_ms: u64,
        running_since_ms: u64,
    },
    ReconcileChild {
        child: ChildDecision,
        observation: ChildEffectObservation,
    },
    ArchiveEnvironment,
    CleanEnvironment,
    FollowUp {
        spec: Option<Box<SpecDraft>>,
        purpose: InputPurpose,
        resume: bool,
        answer: Option<super::amendment::AttentionVersion>,
    },
    AppendInput {
        source: RecordPin,
        purpose: InputPurpose,
    },
    Revise {
        spec: Box<SpecDraft>,
    },
    Pause,
    Resume,
    Cancel,
    Answer {
        attention: u64,
        expected_attention_revision: u64,
    },
    Accept {
        cycle_no: u64,
        spec_revision: u64,
        delivery_version: u64,
    },
    Reopen {
        spec: Option<Box<SpecDraft>>,
    },
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryReason {
    AwaitingResume,
    CheckpointUnproven,
    AuthorityChanged,
    Interrupted,
    MissingReport,
    UnknownEffects,
    SourceUnavailable,
    BudgetExhausted,
    UsageUncertain,
    NoProgress,
    EnvironmentChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkPhase {
    Queued,
    Running,
    NeedsAnswer,
    Reviewable,
    Paused,
    NeedsRecovery,
    Completed,
    EndedWithoutDelivery,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkReceipt {
    pub operation_id: OperationId,
    pub work_id: WorkId,
    pub revision: u64,
    pub event_sequence: u64,
    pub change_cursor: u64,
    pub input_sequence: Option<u64>,
    pub delivery_version: Option<u64>,
    pub attention: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page<T, C = String> {
    pub items: Vec<T>,
    pub next: Option<C>,
}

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEvidence {
    pub requirement: String,
    pub artifact: RecordPin,
    pub evidence: Vec<RecordPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportDraft {
    pub report: RecordPin,
    pub processed_inputs: Vec<u64>,
    pub artifacts: Vec<ArtifactEvidence>,
    pub new_sources: Vec<RecordPin>,
    pub next: ReportNext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildEffectObservation {
    Occurred,
    Partial,
    Absent,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildDecision {
    pub run_id: String,
    pub plan_revision: u32,
    pub execution_id: String,
    pub reason: crate::runtime::graph::model::GraphSuspensionReason,
}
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
