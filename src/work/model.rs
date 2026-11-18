use super::contracts::*;
use miumiu_core::{AssignmentId, WorkBinding, WorkId};
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(crate) const SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSpec {
    pub revision: u64,
    pub definition: SpecDraft,
    pub authorization_source: RecordPin,
}

impl WorkSpec {
    pub(crate) fn sources(&self) -> BTreeSet<RecordPin> {
        let mut pins = BTreeSet::from([
            self.definition.goal.clone(),
            self.authorization_source.clone(),
        ]);
        pins.extend(self.definition.constraints.iter().cloned());
        pins.extend(self.definition.personal_goal.iter().map(|g| g.plan.clone()));
        pins.extend(
            self.definition
                .requirements
                .iter()
                .map(|r| r.description.clone()),
        );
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
    pub question: RecordPin,
    pub choices: Vec<RecordPin>,
    pub status: AttentionStatus,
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
    EnvironmentArchived,
    EnvironmentCleaned,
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
    ContinuationRecovered,
    RoundReserved,
    InputsDelivered,
    ReportProposed,
    RoundFinished,
    RecoveryRequired,
    RecoveryResolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkEvent {
    pub operation_id: mmdb::native_memory::OperationId,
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
pub struct WorkView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<super::GoalState>,
    pub usage: super::usage::WorkUsage,
    pub work_id: WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec: WorkSpec,
    pub phase: WorkPhase,
    pub control_revision: u64,
    pub pause: Option<ControlFact>,
    pub outcome: Option<CycleOutcome>,
    pub recovery: BTreeSet<RecoveryReason>,
    pub active_run: Option<String>,
    pub stop_requested: bool,
    pub execution_sealed: bool,
    pub assignment: Option<WorkBinding>,
    pub pending_inputs: u64,
    pub attention: Option<u64>,
    pub current_delivery: Option<u64>,
    pub sources_available: bool,
    pub related_work: Option<WorkId>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// One explicit continuation applies only after the run it superseded settles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ContinueAfterRound {
    pub run_id: String,
    pub control_revision: u64,
    pub source: RecordPin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum FirstDispatch {
    Assigned,
    Recovered,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChildCheckpoint {
    pub id: String,
    pub invocation: String,
    pub plan_revision: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Continuation {
    pub run_id: String,
    pub binding: WorkBinding,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub next_action: RecordPin,
    pub recovered: Option<WorkBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<ChildCheckpoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorkState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<super::GoalState>,
    pub schema_version: u64,
    /// Absent on pre-B3 cycles; they retain explicit-resume semantics.
    #[serde(default)]
    pub conditional_restart: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<Continuation>,
    #[serde(default)]
    pub queue_cursor: u64,
    /// Leading index component. Keep earlier timestamp keys removable; newly
    /// queued entries share one suffix group and sort only by commit cursor.
    #[serde(default, rename = "queue_since_ms")]
    pub queue_sort_group: u64,
    /// Retained until the first round settles, so an unclaimed reservation can be retired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_dispatch: Option<FirstDispatch>,
    pub work_id: WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub assignment_generation: u64,
    pub assignment: Option<AssignmentId>,
    pub active_run: Option<String>,
    pub execution_sealed: bool,
    pub stop_requested: bool,
    pub pause: Option<ControlFact>,
    pub outcome: Option<CycleOutcome>,
    pub recovery: BTreeSet<RecoveryReason>,
    pub input_sequence: u64,
    pub pending_inputs: u64,
    pub attention_sequence: u64,
    pub attention: Option<u64>,
    pub delivery_sequence: u64,
    pub current_delivery: Option<u64>,
    pub ready: bool,
    #[serde(default)]
    pub answer_priority: bool,
    #[serde(default)]
    pub resume_interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_after_round: Option<ContinueAfterRound>,
    pub last_progress: Option<String>,
    pub related_work: Option<WorkId>,
    pub origin: RecordPin,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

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
                && self.binding() == Some(cp.recovered.unwrap_or(cp.binding))
        })
    }
    pub fn can_run(&self) -> bool {
        self.ready
            && self.outcome.is_none()
            && self.pause.is_none()
            && self.recovery.is_empty()
            && self.attention.is_none()
            && self.active_run.is_none()
            && self.current_delivery.is_none()
            && self.personal_goal.as_ref().is_none_or(|g| g.can_reserve())
    }

    pub fn binding(&self) -> Option<WorkBinding> {
        self.assignment.map(|assignment_id| WorkBinding {
            work_id: self.work_id,
            cycle_no: self.cycle_no,
            assignment_id,
            assignment_generation: self.assignment_generation,
        })
    }

    pub fn view(&self, spec: WorkSpec) -> WorkView {
        WorkView {
            usage: super::usage::WorkUsage::default(),
            personal_goal: self.personal_goal.clone(),
            work_id: self.work_id,
            revision: self.revision,
            cycle_no: self.cycle_no,
            spec,
            phase: self.phase(),
            control_revision: self.control_revision,
            pause: self.pause.clone(),
            outcome: self.outcome.clone(),
            recovery: self.recovery.clone(),
            active_run: self.active_run.clone(),
            stop_requested: self.stop_requested,
            execution_sealed: self.execution_sealed,
            assignment: self.binding(),
            pending_inputs: self.pending_inputs,
            attention: self.attention,
            current_delivery: self.current_delivery,
            sources_available: true,
            related_work: self.related_work,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Assignment {
    pub binding: WorkBinding,
    pub session_id: String,
    pub environment_id: Option<String>,
    pub feature_digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RoundStatus {
    Reserved,
    Delivered,
    Settled {
        outcome: RoundOutcome,
        report_applied: bool,
    },
}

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReportProposal {
    pub run_id: String,
    pub binding: WorkBinding,
    pub spec_revision: u64,
    pub draft: ReportDraft,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProgressEvidence {
    pub cycle_no: u64,
    pub source: RecordPin,
    pub run_id: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Stored<T> {
    pub value: T,
    pub revision: u64,
}

pub(crate) struct Snapshot {
    pub state: WorkState,
    pub spec: WorkSpec,
    pub cycle: Stored<WorkCycle>,
    pub attention: Option<Stored<Attention>>,
    pub round: Option<Stored<ExecutionRound>>,
    pub report: Option<ReportProposal>,
    pub inputs: Vec<Stored<WorkInput>>,
    pub delivery: Option<Delivery>,
    pub seen_evidence: BTreeSet<RecordPin>,
}

pub(crate) enum RecordChange {
    Spec(WorkSpec),
    Cycle(Stored<WorkCycle>),
    Input(Stored<WorkInput>),
    Attention(Stored<Attention>),
    Assignment(Assignment),
    Round(Stored<ExecutionRound>),
    Report(ReportProposal),
    Delivery(Delivery),
    ProgressEvidence(ProgressEvidence),
}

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
