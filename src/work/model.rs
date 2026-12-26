#[cfg(feature = "feature-work")]
use crate::agent::types::TokenUsage;
use crate::harness::round::OwnerReport;
#[cfg(feature = "feature-work")]
use crate::runtime::execution::ModelCall;
#[cfg(feature = "feature-work")]
use miumiu_core::{AssignmentId, FeatureSnapshot};
use miumiu_core::{WorkBinding, WorkId};
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub use miumiu_contracts::work::{
    ArtifactEvidence, ChildDecision, ChildEffectObservation, CompletionPolicy,
    DeliveryRequirement, InputPurpose, Mandate, Page, RecoveryReason, SpecDraft, WorkAction,
    WorkBudget, WorkError, WorkOrchestration, WorkPhase, WorkReceipt, WorkResource, WorkResult,
    WorkUserAction, DEFAULT_PAGE_SIZE, MAX_COMMAND_BYTES, MAX_DELIVERABLES, MAX_PAGE_SIZE,
    MAX_ROUND_INPUTS,
};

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

#[cfg(feature = "feature-work")]
pub(crate) fn orchestration_compiled(mode: WorkOrchestration) -> bool {
    match mode {
        WorkOrchestration::Graph => cfg!(feature = "feature-work-graph"),
        WorkOrchestration::Delegate => cfg!(feature = "feature-delegate"),
    }
}

#[derive(Debug, Clone)]
pub enum WorkQuery {
    PendingAttention { after: Option<String>, limit: usize },
    Get(WorkId),
    List {
        phase: Option<WorkPhase>,
        after: Option<String>,
        limit: usize,
    },
    Events { work_id: WorkId, after: u64, limit: usize },
    Changes { after: u64, limit: usize },
    Inputs { work_id: WorkId, after: u64, limit: usize },
    Deliveries { work_id: WorkId, after: u64, limit: usize },
    Cycles { work_id: WorkId, after: u64, limit: usize },
    Attention { work_id: WorkId, after: u64, limit: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum WorkQueryResult {
    Work(WorkView),
    List(Page<WorkView>),
    Events(Page<WorkEvent, u64>),
    Inputs(Page<WorkInput, u64>),
    Deliveries(Page<Delivery, u64>),
    Cycles(Page<WorkCycle, u64>),
    Attention(Page<Attention, u64>),
}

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
    /// Asks the owner, before the next round, for the decision `child`
    /// that one of the Work's graphs waits for and no question of the Work
    /// carries (`WorkDriver::ask_steps_in_doubt`).
    AskChildDecision {
        child: ChildDecision,
        question: String,
        choices: Vec<String>,
    },
}

#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReportDraft {
    pub report: RecordPin,
    pub processed_inputs: Vec<u64>,
    pub artifacts: Vec<ArtifactEvidence>,
    pub new_sources: Vec<RecordPin>,
    pub next: ReportNext,
}

#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
impl ReportDraft {
    /// The draft as the harness keeps it with the attempt it reports on.
    pub(crate) fn owner_report(&self) -> anyhow::Result<OwnerReport> {
        Ok(OwnerReport(serde_json::to_value(self)?))
    }

    /// The draft the harness kept with an attempt as `report`.
    pub(crate) fn from_owner_report(report: &OwnerReport) -> anyhow::Result<Self> {
        Ok(serde_json::from_value(report.0.clone())?)
    }
}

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

pub(crate) const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentKind {
    Input,
    Source {
        location: String,
        truncated: bool,
    },
    Artifact {
        artifact_id: String,
        version: u64,
        title: String,
    },
    Report,
    Note,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentRecord {
    pub pin: RecordPin,
    pub work_id: Option<WorkId>,
    pub binding: Option<WorkBinding>,
    pub run_id: Option<String>,
    pub kind: ContentKind,
    pub sha256: String,
    pub bytes: usize,
    pub sources: Vec<RecordPin>,
    pub saved_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReview {
    Pending,
    Approved,
    ChangesRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalState {
    pub session: String,
    pub review: PlanReview,
    pub review_source: Option<RecordPin>,
    pub rounds_used: u64,
    pub max_rounds: u64,
    #[serde(default)]
    pub eligible_since_ms: u64,
    pub next_trigger_ms: Option<u64>,
    pub last_trigger_ms: Option<u64>,
    pub waiting_for_trigger: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalTodo {
    pub requirement: String,
    pub text: String,
    pub delivered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGoal {
    pub work_id: WorkId,
    pub revision: u64,
    pub state: GoalState,
    pub work_phase: WorkPhase,
    pub goal: String,
    pub completion: CompletionPolicy,
    pub plan: String,
    pub schedule: Option<miumiu_contracts::work::GoalSchedule>,
    pub todo: Vec<GoalTodo>,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CallState {
    Reserved,
    Unknown,
    Known(TokenUsage),
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CallRecord {
    pub call: ModelCall,
    pub state: CallState,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkUsage {
    pub model_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub reserved_tokens: u64,
    pub unsettled_calls: u64,
    pub active_ms: u64,
    pub open_segments: u64,
    #[serde(default)]
    pub unknown_harness_call_counts: u64,
    #[serde(default)]
    pub unknown_harness_token_totals: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub finished_segments: BTreeMap<String, u64>,
    #[cfg(feature = "feature-work")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) calls: BTreeMap<String, CallRecord>,
    #[cfg(not(feature = "feature-work"))]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    calls: BTreeMap<String, serde_json::Value>,
}

impl WorkUsage {
    #[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
    pub(crate) fn blocked(&self, budget: &WorkBudget) -> Option<RecoveryReason> {
        if (budget.max_tokens.is_some()
            && (self.unsettled_calls > 0 || self.unknown_harness_token_totals > 0))
            || (budget.max_model_calls.is_some() && self.unknown_harness_call_counts > 0)
            || (budget.max_active_ms.is_some() && self.open_segments > 0)
        {
            return Some(RecoveryReason::UsageUncertain);
        }
        if budget
            .max_model_calls
            .is_some_and(|max| self.model_calls >= max)
            || budget
                .max_tokens
                .is_some_and(|max| self.total_tokens >= max)
            || budget
                .max_active_ms
                .is_some_and(|max| self.active_ms >= max)
        {
            return Some(RecoveryReason::BudgetExhausted);
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSpec {
    pub revision: u64,
    pub definition: SpecDraft,
    pub authorization_source: RecordPin,
}

#[cfg(feature = "feature-work")]
impl WorkSpec {
    pub(crate) fn sources(&self) -> BTreeSet<RecordPin> {
        let mut pins = BTreeSet::from([self.authorization_source.clone()]);
        pins.extend(self.definition.related_artifacts.iter().cloned());
        pins
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlFact {
    pub source: RecordPin,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Completion {
    pub delivery_version: u64,
    pub spec_revision: u64,
    pub method: CompletionPolicy,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub delivery_version: u64,
    pub spec_revision: u64,
    pub source: RecordPin,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CycleOutcome {
    Completed { completion: Completion },
    Cancelled { source: RecordPin, at_ms: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCycle {
    pub number: u64,
    pub initial_spec_revision: u64,
    pub started_at_ms: u64,
    pub outcome: Option<CycleOutcome>,
    pub acceptance: Option<Acceptance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputStatus {
    Pending,
    Processed { run_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInput {
    pub sequence: u64,
    pub cycle_no: u64,
    pub source: RecordPin,
    pub purpose: InputPurpose,
    pub status: InputStatus,
    pub last_delivered_run: Option<String>,
    pub received_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionStatus {
    Pending,
    Answered {
        source: RecordPin,
        input_sequence: u64,
    },
    Superseded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<ChildDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_answer: Option<bool>,
    pub id: u64,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub question: String,
    pub choices: Vec<String>,
    pub status: AttentionStatus,
}

#[cfg_attr(not(feature = "feature-work"), allow(dead_code))]
impl Attention {
    /// What the owner's answer says of the step a Work graph asked about
    /// when its effect was in doubt: confirmed is `Occurred`, denied
    /// `Absent`, the only two answers that question offers. None for any
    /// other attention, and before it is answered.
    pub(crate) fn step_observation(&self) -> Option<ChildEffectObservation> {
        let child = self.child.as_ref()?;
        if child.reason != miumiu_contracts::graph::model::GraphSuspensionReason::EffectUnknown {
            return None;
        }
        Some(if self.child_answer? { ChildEffectObservation::Occurred } else { ChildEffectObservation::Absent })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub version: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub run_id: String,
    pub report: RecordPin,
    pub artifacts: Vec<ArtifactEvidence>,
    pub created_at_ms: u64,
}

#[cfg(feature = "feature-work")]
impl Delivery {
    pub(crate) fn sources(&self) -> BTreeSet<RecordPin> {
        let mut pins = BTreeSet::from([self.report.clone()]);
        for artifact in &self.artifacts {
            pins.insert(artifact.artifact.clone());
            pins.extend(artifact.evidence.iter().cloned());
        }
        pins
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkEventKind {
    PlanReviewed,
    ScheduledInput,
    ScheduledOccurrenceSkipped,
    Created,
    InputReceived,
    SpecRevised,
    Paused,
    Resumed,
    Cancelled,
    AnswerReceived,
    Accepted,
    Reopened,
    RetryRequested,
    Assigned,
    RoundReserved,
    InputsDelivered,
    ReportProposed,
    RoundFinished,
    RecoveryRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkEvent {
    pub operation_id: mmdb::OperationId,
    pub work_id: WorkId,
    pub sequence: u64,
    pub revision: u64,
    pub change_cursor: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub assignment: Option<WorkBinding>,
    pub run_id: Option<String>,
    pub input_sequence: Option<u64>,
    pub delivery_version: Option<u64>,
    pub attention: Option<u64>,
    pub kind: WorkEventKind,
    pub source: Option<RecordPin>,
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCore {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<GoalState>,
    pub work_id: WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub control_revision: u64,
    pub pause: Option<ControlFact>,
    pub outcome: Option<CycleOutcome>,
    pub recovery: BTreeSet<RecoveryReason>,
    pub active_run: Option<String>,
    pub stop_requested: bool,
    pub execution_sealed: bool,
    pub pending_inputs: u64,
    pub attention: Option<u64>,
    pub current_delivery: Option<u64>,
    pub related_work: Option<WorkId>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkView {
    #[serde(flatten)]
    pub core: WorkCore,
    pub usage: WorkUsage,
    pub spec: WorkSpec,
    pub phase: WorkPhase,
    pub assignment: Option<WorkBinding>,
    pub sources_available: bool,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Continuation {
    pub run_id: String,
    pub binding: WorkBinding,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub next_action: String,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkState {
    #[serde(flatten)]
    pub core: WorkCore,
    pub schema_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<Continuation>,
    #[serde(default)]
    pub queue_cursor: u64,
    pub spec_revision: u64,
    pub assignment_generation: u64,
    pub assignment: Option<AssignmentId>,
    pub input_sequence: u64,
    pub attention_sequence: u64,
    pub delivery_sequence: u64,
    pub ready: bool,
    #[serde(default)]
    pub answer_priority: bool,
    #[serde(default)]
    pub continue_after_stop: bool,
    pub last_progress: Option<String>,
    pub origin: RecordPin,
}

#[cfg(feature = "feature-work")]
impl std::ops::Deref for WorkState {
    type Target = WorkCore;
    fn deref(&self) -> &WorkCore {
        &self.core
    }
}
#[cfg(feature = "feature-work")]
impl std::ops::DerefMut for WorkState {
    fn deref_mut(&mut self) -> &mut WorkCore {
        &mut self.core
    }
}
impl std::ops::Deref for WorkView {
    type Target = WorkCore;
    fn deref(&self) -> &WorkCore {
        &self.core
    }
}
impl std::ops::DerefMut for WorkView {
    fn deref_mut(&mut self) -> &mut WorkCore {
        &mut self.core
    }
}

#[cfg(feature = "feature-work")]
impl WorkState {
    pub fn phase(&self) -> WorkPhase {
        if let Some(outcome) = &self.outcome {
            return match outcome {
                CycleOutcome::Completed { .. } => WorkPhase::Completed,
                CycleOutcome::Cancelled { .. } => WorkPhase::EndedWithoutDelivery,
            };
        }
        if self.pause.is_some() {
            WorkPhase::Paused
        } else if !self.recovery.is_empty() {
            WorkPhase::NeedsRecovery
        } else if self.attention.is_some() {
            WorkPhase::NeedsAnswer
        } else if self.active_run.is_some() {
            WorkPhase::Running
        } else if self.current_delivery.is_some() {
            WorkPhase::Reviewable
        } else if self.personal_goal.as_ref().is_some_and(|g| {
            g.review != super::PlanReview::Approved || g.rounds_used >= g.max_rounds
        }) {
            WorkPhase::Paused
        } else {
            WorkPhase::Queued
        }
    }

    pub fn current_continuation(&self) -> Option<&Continuation> {
        self.continuation.as_ref().filter(|cp| {
            cp.spec_revision == self.spec_revision
                && cp.control_revision == self.control_revision
                && self.binding() == Some(cp.binding)
        })
    }
    pub(super) fn can_run_base(&self) -> bool {
        self.outcome.is_none()
            && self.pause.is_none()
            && self.recovery.is_empty()
            && self.attention.is_none()
            && self.active_run.is_none()
            && self.current_delivery.is_none()
    }
    pub fn can_run(&self) -> bool {
        self.ready && self.can_run_base() && self.personal_goal.as_ref().is_none_or(|g| g.can_reserve())
    }

    pub fn binding(&self) -> Option<WorkBinding> {
        self.assignment.map(|assignment_id| WorkBinding {
            work_id: self.work_id,
            cycle_no: self.cycle_no,
            assignment_id,
            assignment_generation: self.assignment_generation,
        })
    }

    pub fn is_round_current(
        &self,
        binding: WorkBinding,
        run_id: &str,
        spec_revision: u64,
        control_revision: u64,
    ) -> bool {
        self.binding() == Some(binding)
            && self.active_run.as_deref() == Some(run_id)
            && self.spec_revision == spec_revision
            && self.control_revision == control_revision
            && self.pause.is_none()
            && self.outcome.is_none()
            && self.recovery.is_empty()
            && !self.stop_requested
    }

    pub fn view(&self, spec: WorkSpec) -> WorkView {
        WorkView {
            core: self.core.clone(),
            usage: WorkUsage::default(),
            spec,
            phase: self.phase(),
            assignment: self.binding(),
            sources_available: true,
        }
    }
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Assignment {
    pub binding: WorkBinding,
    pub session_id: String,
    pub environment_id: Option<String>,
    pub feature_digest: String,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RoundStatus {
    Reserved,
    Delivered,
    Settled {
        outcome: RoundOutcome,
        report_applied: bool,
    },
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExecutionRound {
    pub run_id: String,
    pub binding: WorkBinding,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub inputs: Vec<u64>,
    pub history: Option<RecordPin>,
    pub report_submitted: bool,
    pub status: RoundStatus,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReportProposal {
    pub run_id: String,
    pub binding: WorkBinding,
    pub spec_revision: u64,
    pub draft: ReportDraft,
}

#[cfg(feature = "feature-work")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProgressEvidence {
    pub cycle_no: u64,
    pub source: RecordPin,
    pub run_id: String,
}

#[cfg(feature = "feature-work")]
pub(crate) struct Snapshot {
    pub state: WorkState,
    pub spec: WorkSpec,
    pub cycle: WorkCycle,
    pub attention: Option<Attention>,
    pub round: Option<ExecutionRound>,
    pub report: Option<ReportProposal>,
    pub inputs: Vec<WorkInput>,
    pub delivery: Option<Delivery>,
    pub seen_evidence: BTreeSet<RecordPin>,
}

#[cfg(feature = "feature-work")]
pub(crate) enum RecordChange {
    Spec(WorkSpec),
    Cycle(WorkCycle),
    Input(WorkInput),
    Attention(Attention),
    Assignment(Assignment),
    Round(ExecutionRound),
    Report(ReportProposal),
    Delivery(Delivery),
    ProgressEvidence(ProgressEvidence),
}

#[cfg(feature = "feature-work")]
pub(crate) struct Change {
    pub child_checkpoint: Vec<mmdb::NamespacedStateMutation>,
    pub state: WorkState,
    pub records: Vec<RecordChange>,
    pub event: WorkEventKind,
    pub source: Option<RecordPin>,
    pub required_sources: BTreeSet<RecordPin>,
    pub input_sequence: Option<u64>,
    pub delivery_version: Option<u64>,
    pub attention: Option<u64>,
    pub run_id: Option<String>,
    pub execution_binding: Option<WorkBinding>,
}

#[cfg(feature = "feature-work")]
impl Change {
    pub fn new(state: WorkState, event: WorkEventKind, source: Option<RecordPin>) -> Self {
        Self {
            state,
            records: Vec::new(),
            event,
            child_checkpoint: Vec::new(),
            required_sources: source.iter().cloned().collect(),
            source,
            input_sequence: None,
            delivery_version: None,
            attention: None,
            run_id: None,
            execution_binding: None,
        }
    }
}
