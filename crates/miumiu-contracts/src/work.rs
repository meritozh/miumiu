//! Work commands, declared grants, versioned results and reconciliation facts.
use chrono::{DateTime, FixedOffset};
use miumiu_core::{FeatureSnapshot, WorkId};
use mmdb::{context::RecordPin, native_memory::OperationId};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};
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
    CodingProject(CodingProject),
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
    pub fn inherit(&mut self, defaults: &Self) {
        self.max_model_calls = self.max_model_calls.or(defaults.max_model_calls);
        self.max_tokens = self.max_tokens.or(defaults.max_tokens);
        self.max_active_ms = self.max_active_ms.or(defaults.max_active_ms);
    }
}

pub use miumiu_core::work::WorkOrchestration;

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
    pub personal_goal: Option<GoalPlan>,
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
        answer: Option<AttentionVersion>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactEvidence {
    pub requirement: String,
    pub artifact: RecordPin,
    pub evidence: Vec<RecordPin>,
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
    pub reason: crate::graph::model::GraphSuspensionReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalPlanInput {
    pub session: String,
    pub plan: String,
    pub max_rounds: u64,
    #[serde(default)]
    pub schedule: Option<GoalSchedule>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSchedule {
    /// Absolute trigger with its explicit time zone offset. Repetition uses
    /// elapsed seconds, so no ambiguous local clock time is reinterpreted.
    pub first_at: DateTime<FixedOffset>,
    #[serde(default)]
    pub interval_seconds: Option<u32>,
    pub missed: MissedTrigger,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedTrigger {
    Skip,
    Latest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPlan {
    pub session: String,
    pub plan: RecordPin,
    pub max_rounds: u64,
    pub schedule: Option<GoalSchedule>,
}
impl GoalPlanInput {
    pub fn pinned(&self, plan: RecordPin) -> GoalPlan {
        GoalPlan {
            session: self.session.clone(),
            plan,
            max_rounds: self.max_rounds,
            schedule: self.schedule.clone(),
        }
    }
    pub fn validate(&self) -> WorkResult<()> {
        if self.session.trim().is_empty()
            || self.session.len() > 128
            || self.session.chars().any(char::is_control)
            || self.plan.trim().is_empty()
            || self.plan.len() > 16 * 1024
            || self.max_rounds == 0
            || self
                .schedule
                .as_ref()
                .is_some_and(|s| s.first_at.timestamp_millis() < 0 || s.interval_seconds == Some(0))
        {
            return Err(WorkError::Invalid(
                "a goal needs a session, plan, positive round allowance and valid schedule",
            ));
        }
        Ok(())
    }
}

impl GoalSchedule {
    pub fn occurrence(
        &self,
        due: u64,
        now: u64,
        eligible_since_ms: u64,
    ) -> WorkResult<(u64, Option<u64>, bool)> {
        let elapsed = now
            .checked_sub(due)
            .ok_or(WorkError::Blocked("trigger is not due"))?;
        let step = self.interval_seconds.map(|n| u64::from(n) * 1000);
        let latest = step.map_or(due, |n| now - elapsed % n);
        let next = step
            .map(|n| latest.checked_add(n).ok_or(WorkError::LimitExceeded))
            .transpose()?;
        let deliver = self.missed == MissedTrigger::Latest || latest >= eligible_since_ms;
        Ok((latest, next, deliver))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodingProject {
    pub repository: PathBuf,
    #[serde(default = "head")]
    pub base: String,
    #[serde(default)]
    pub shell: bool,
}
fn head() -> String {
    "HEAD".into()
}

impl CodingProject {
    pub fn valid_resolved(&self) -> bool {
        self.repository.is_absolute()
            && matches!(self.base.len(), 40 | 64)
            && self.base.bytes().all(|c| c.is_ascii_hexdigit())
    }
    pub fn from_resources(resources: &[WorkResource]) -> Option<&Self> {
        resources.iter().find_map(|r| {
            if let WorkResource::CodingProject(p) = r {
                Some(p)
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextAmendment {
    Add { text: String },
    Replace { reference: RecordPin, text: String },
    Remove { reference: RecordPin },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BudgetAmendment {
    #[default]
    Keep,
    Set(u64),
    Clear,
}
impl BudgetAmendment {
    pub fn apply(&self, value: &mut Option<u64>) {
        match self {
            Self::Keep => {}
            Self::Set(v) => *value = Some(*v),
            Self::Clear => *value = None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecAmendment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<GoalPlanInput>,
    pub base_spec_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub requirements: Vec<TextAmendment>,
    #[serde(default)]
    pub constraints: Vec<TextAmendment>,
    #[serde(default)]
    pub add_directories: Vec<PathBuf>,
    #[serde(default)]
    pub remove_directories: Vec<PathBuf>,
    #[serde(default)]
    pub add_web_origins: Vec<String>,
    #[serde(default)]
    pub remove_web_origins: Vec<String>,
    #[serde(default)]
    pub completion: Option<CompletionPolicy>,
    #[serde(default)]
    pub max_model_calls: BudgetAmendment,
    #[serde(default)]
    pub max_tokens: BudgetAmendment,
    #[serde(default)]
    pub max_active_ms: BudgetAmendment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttentionVersion {
    pub attention: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchSpec {
    #[serde(
        default,
        skip_serializing_if = "crate::harness::HarnessSelection::is_default"
    )]
    pub harness: crate::harness::HarnessSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<GoalPlanInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<CodingProject>,
    pub goal: String,
    pub requirements: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub directories: Vec<PathBuf>,
    #[serde(default)]
    pub web_origins: Vec<String>,
    #[serde(default = "human_review")]
    pub completion: CompletionPolicy,
    #[serde(default)]
    pub budget: WorkBudget,
}
fn human_review() -> CompletionPolicy {
    CompletionPolicy::HumanReview
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCreateRequest {
    pub operation_id: OperationId,
    pub spec: ResearchSpec,
    pub related_work: Option<WorkId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_artifacts: Vec<mmdb::context::RecordPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCommandRequest {
    pub operation_id: OperationId,
    pub expected_revision: u64,
    pub text: String,
    pub action: WorkUserAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkUserAction {
    ReviewPlan {
        approved: bool,
    },
    ReconcileChild {
        child: ChildDecision,
        observation: ChildEffectObservation,
    },
    ArchiveEnvironment,
    CleanEnvironment,
    FollowUp {
        amendment: Option<SpecAmendment>,
        purpose: InputPurpose,
        resume: bool,
        answer: Option<AttentionVersion>,
    },
    Append {
        purpose: InputPurpose,
    },
    Revise {
        spec: ResearchSpec,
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
    Retry,
    Reopen {
        spec: Option<ResearchSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkOperationStatus {
    Accepted {
        receipt: WorkReceipt,
    },
    Rejected {
        message: String,
    },
    Pending,
    /// Absence is not proof that a request had no effect.
    Unknown,
}
