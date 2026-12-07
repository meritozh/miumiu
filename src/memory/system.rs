//! Transport-independent, evidence-first memory lifecycle and durable outbox.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use mmdb::native_memory::{
    Actor, AdjudicationAuthority, ArtifactCollectionId, ArtifactCollectionReceipt,
    ArtifactPassageBatchReceipt, ArtifactSnapshotBlob, ArtifactSnapshotId, ArtifactSnapshotReceipt,
    ClaimDomain, ClaimId, CorrectUserClaim, EvidenceId, InspectedRecord, MemoryDatabase,
    NewArtifactCollection, NewArtifactPassage, NewArtifactPassageBatch, NewArtifactSnapshot,
    NewRecallFeedback, OperationContext, OperationId, ProposalAdjudication,
    ProposalAdjudicationReceipt, ProposalDecision, ProposalId, ProposalReviewCase,
    ProposalReviewCaseId, ProposalRevisionHeader, PurgePreview as NativePurgePreview, RecallCaseId,
    RecallFeedback, RecallFeedbackKind, RecallQuery, RecordRef, RecordRevisionPin,
    RememberUserClaim, RevisionSelector, Scope, TemporalFacts, MAX_OPERATOR_LIST_LIMIT,
};
#[cfg(test)]
use mmdb::native_memory::{EvidenceClass, EvidenceLifecycle, NewEvidence};
use mmdb::{NamespacedStateMutation, StateEntry, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OnceCell, OwnedMutexGuard};

#[cfg(any(test, feature = "feature-memory"))]
use crate::memory::inference::MemoryInference;
use crate::memory::pipeline::{
    deterministic_ulid, DurablePipelineState, MemoryPipelineWorker, PipelineJob,
};
#[cfg(test)]
use crate::memory::pipeline::source_job_id_for_run;
use crate::memory::recall::memory_citation_from_native;
#[cfg(test)]
use crate::memory::recall::{
    bounded_native_source_text, bounded_native_text, MAX_NATIVE_RECALL_QUERY_BYTES,
};
pub use crate::memory::recall::{MemoryCitation, MemoryEvidenceCitation};
use crate::memory::sources::{
    evidence_source_session_prefix, purge_cleanup, resolve_evidence, NS_EVIDENCE_SOURCES,
    NS_EVIDENCE_SOURCES_BY_SESSION,
};
#[cfg(test)]
use crate::memory::sources::pin_runtime_source_snapshot;
pub use crate::memory::sources::{CanonicalRuntimeSourceKind, CanonicalRuntimeSourcePin};
use crate::runtime::store::RuntimeStore;

pub const DEFAULT_RECALL_CANDIDATES: usize = 25;

const NS_OUTBOX: &str = "assistant_memory.outbox.v1";
const NS_PURGE_PREVIEWS: &str = "assistant_memory.purge_previews.v1";
const NS_RUNTIME_ERA: &str = "assistant_memory.era.v1";
const RUNTIME_ERA_KEY: &[u8] = b"active";
const JOB_KEY_PREFIX: &[u8] = b"job/";
const OP_KEY_PREFIX: &[u8] = b"op/";
const JOB_SCHEMA_VERSION: u32 = 4;
const MAX_PIPELINE_ATTEMPTS: u32 = 3;
pub(crate) const MAX_DRAIN_BATCH: usize = 64;

const MEMORY_RUNTIME_NAMESPACES: &[&str] = &[
    NS_OUTBOX,
    NS_PURGE_PREVIEWS,
    NS_EVIDENCE_SOURCES,
    NS_EVIDENCE_SOURCES_BY_SESSION,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RuntimeMemoryEra {
    schema_version: u32,
    memory_era_id: String,
}

/// Retire every runtime projection owned by semantic memory when its physical
/// store advances to a new era. Conversation, run, tool, and workflow
/// namespaces are deliberately absent from `MEMORY_RUNTIME_NAMESPACES`.
pub(crate) fn reconcile_runtime_memory_era(
    state: &StateStore,
    current_memory_era_id: &str,
) -> anyhow::Result<bool> {
    anyhow::ensure!(
        !current_memory_era_id.trim().is_empty(),
        "memory era id must not be empty"
    );
    let marker = state.get(NS_RUNTIME_ERA, RUNTIME_ERA_KEY)?;
    if marker
        .as_ref()
        .and_then(|entry| serde_json::from_value::<RuntimeMemoryEra>(entry.value.clone()).ok())
        .is_some_and(|era| era.schema_version == 1 && era.memory_era_id == current_memory_era_id)
    {
        return Ok(false);
    }

    let mut mutations = Vec::new();
    for namespace in MEMORY_RUNTIME_NAMESPACES {
        mutations.extend(
            state
                .scan_prefix(namespace, [], usize::MAX)?
                .into_iter()
                .map(|entry| {
                    NamespacedStateMutation::new(
                        *namespace,
                        StateMutation::Delete {
                            key: entry.key,
                            expected_revision: Some(entry.revision),
                        },
                    )
                }),
        );
    }
    mutations.push(NamespacedStateMutation::new(
        NS_RUNTIME_ERA,
        StateMutation::Put {
            key: RUNTIME_ERA_KEY.to_vec(),
            value: serde_json::to_value(RuntimeMemoryEra {
                schema_version: 1,
                memory_era_id: current_memory_era_id.to_string(),
            })?,
            expected_revision: Some(marker.as_ref().map_or(0, |entry| entry.revision)),
        },
    ));
    state.apply_namespaced(mutations)?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TerminalTurnOutcome {
    Completed {
        committed_assistant_message_id: Option<String>,
    },
    Failed {
        model_started: bool,
    },
    Cancelled {
        model_started: bool,
    },
    Interrupted {
        model_started: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxDurability {
    Durable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadLetterReason {
    InvalidJobIdentity,
    InvalidPipelineState,
    PipelineAttemptsExhausted,
    PipelineTimeoutsExhausted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOutboxJobState {
    PendingProcessing,
    Completed,
    Retryable,
    DeadLetter,
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryOutboxJob {
    pub job_id: String,
    pub run_id: String,
    pub session_id: String,
    pub state: MemoryOutboxJobState,
    pub outbox_revision: u64,
    pub boundary_attempts: u32,
    pub pipeline_attempts: u32,
    pub next_attempt_at_ms: Option<i64>,
    pub dead_letter_reason: Option<DeadLetterReason>,
}

/// Content-free durable outbox state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableMemoryJob {
    schema_version: u32,
    job_id: String,
    run_id: String,
    session_id: String,
    memory_era_id: mmdb::native_memory::EraId,
    state: MemoryOutboxJobState,
    pipeline_attempts: u32,
    next_attempt_at_ms: Option<i64>,
    dead_letter_reason: Option<DeadLetterReason>,
    evidence_id: EvidenceId,
    recall_case_id: RecallCaseId,
    terminal_outcome: TerminalTurnOutcome,
    tool_outcome_ids: Vec<String>,
    pipeline: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OutboxOperatorAction {
    Retry,
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OutboxOperatorReceipt {
    schema_version: u32,
    operation_id: OperationId,
    action: OutboxOperatorAction,
    run_id: String,
    expected_revision: u64,
    job: MemoryOutboxJob,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DrainReport {
    pub accepted_jobs: usize,
    pub completed_jobs: usize,
    pub pending_jobs: usize,
    pub fully_drained: bool,
    pub blocked: bool,
    pub timed_out: bool,
    pub requested_timeout_ms: u64,
    pub durability: OutboxDurability,
    #[serde(skip)]
    pub(crate) retired_jobs: usize,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecallBatch {
    pub case_id: RecallCaseId,
    pub case_revision: u64,
    pub citations: Vec<MemoryCitation>,
}

impl fmt::Debug for MemoryRecallBatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryRecallBatch")
            .field("case_id", &self.case_id)
            .field("case_revision", &self.case_revision)
            .field("citations", &self.citations)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "selector", rename_all = "snake_case")]
pub enum PurgeSelector {
    Record { record: RecordRef },
}

#[derive(Clone)]
pub enum RuntimeMemoryCommand {
    Recall { query: String, limit: usize },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum OperatorMemoryCommand {
    Recall {
        query: String,
        limit: usize,
    },
    RememberUserClaim {
        operation_id: OperationId,
        domain: UserClaimDomain,
        evidence_text: String,
        proposition: String,
        observed_at_ms: i64,
    },
    Inspect {
        record: RecordRef,
        revision: Option<u64>,
    },
    CorrectUserClaim {
        operation_id: OperationId,
        claim_id: ClaimId,
        expected_revision: u64,
        evidence_text: String,
        replacement_proposition: String,
        observed_at_ms: i64,
    },
    Retract {
        record: RecordRef,
        expected_revision: u64,
    },
    PreviewPurge {
        selector: PurgeSelector,
    },
    ConfirmPurge {
        preview_token: String,
    },
    ListUnresolvedJobs {
        limit: usize,
    },
    ListDeadLetterJobs {
        limit: usize,
    },
    RetryDeadLetterJob {
        operation_id: OperationId,
        run_id: String,
        expected_revision: u64,
    },
    DiscardDeadLetterJob {
        operation_id: OperationId,
        run_id: String,
        expected_revision: u64,
    },
    ListProposals {
        queue: ProposalQueue,
        limit: usize,
    },
    AdjudicateProposal {
        operation_id: OperationId,
        proposal_id: ProposalId,
        expected_proposal_revision: u64,
        review_case_id: ProposalReviewCaseId,
        expected_review_revision: u64,
        decision: ProposalDecision,
    },
    RecordRecallFeedback {
        operation_id: OperationId,
        recall_case_id: RecallCaseId,
        recall_case_revision: u64,
        candidate: Option<RecordRevisionPin>,
        kind: RecallFeedbackKind,
    },
    CreateArtifactCollection {
        operation_id: OperationId,
        label: String,
    },
    RecallArtifactCollection {
        query: String,
        collection_id: ArtifactCollectionId,
        limit: usize,
    },
    ImportArtifactSnapshot {
        operation_id: OperationId,
        collection_id: ArtifactCollectionId,
        expected_collection_revision: u64,
        observed_at_ms: i64,
        media_type: String,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
    CreateArtifactPassages {
        operation_id: OperationId,
        snapshot_id: ArtifactSnapshotId,
        expected_snapshot_revision: u64,
        passages: Vec<NewArtifactPassage>,
    },
    MaterializeArtifactSnapshot {
        snapshot_id: ArtifactSnapshotId,
    },
    ResolveEvidenceSource {
        evidence_id: EvidenceId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalQueue {
    All,
    PendingReview,
    AwaitingAdjudication,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalQueueEntry {
    pub proposal: ProposalRevisionHeader,
    pub latest_review: Option<ProposalReviewCase>,
}

/// User-authoritative personal claim families supported by the Phase-1 seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserClaimDomain {
    Profile,
    Preference,
    Note,
}

impl UserClaimDomain {
    fn native(self) -> ClaimDomain {
        match self {
            Self::Profile => ClaimDomain::UserProfile,
            Self::Preference => ClaimDomain::UserPreference,
            Self::Note => ClaimDomain::UserNote,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryResponse {
    Recall {
        batch: MemoryRecallBatch,
    },
    Remembered {
        evidence_id: EvidenceId,
        evidence_revision: u64,
        claim_id: ClaimId,
        claim_revision: u64,
    },
    Inspected {
        record: Box<InspectedRecord>,
    },
    Corrected {
        correction_evidence_id: EvidenceId,
        superseded_claim_id: ClaimId,
        superseded_claim_revision: u64,
        replacement_claim_id: ClaimId,
        replacement_claim_revision: u64,
        supersedes_relation_id: mmdb::native_memory::RelationId,
        supersedes_relation_revision: u64,
        invalidation_count: usize,
    },
    Retraction {
        record: RecordRef,
        revision: u64,
    },
    PurgePreview {
        preview_token: String,
        target: RecordRef,
        payloads_to_make_unavailable: u32,
        invalidation_count: usize,
        expires_at_ms: i64,
    },
    PurgeCommitted {
        target: RecordRef,
        invalidated_count: usize,
        payloads_made_unavailable: u32,
    },
    OutboxJobs {
        jobs: Vec<MemoryOutboxJob>,
    },
    OutboxJobRetried {
        operation_id: OperationId,
        job: MemoryOutboxJob,
    },
    OutboxJobDiscarded {
        operation_id: OperationId,
        job: MemoryOutboxJob,
    },
    Proposals {
        queue: ProposalQueue,
        entries: Vec<ProposalQueueEntry>,
    },
    ProposalAdjudicated {
        receipt: ProposalAdjudicationReceipt,
    },
    RecallFeedbackRecorded {
        feedback: RecallFeedback,
    },
    ArtifactCollectionCreated {
        receipt: ArtifactCollectionReceipt,
    },
    ArtifactSnapshotImported {
        receipt: ArtifactSnapshotReceipt,
    },
    ArtifactPassagesCreated {
        receipt: ArtifactPassageBatchReceipt,
    },
    ArtifactSnapshotMaterialized {
        blob: Option<MaterializedArtifactSnapshot>,
    },
    EvidenceSourceResolved {
        pin: CanonicalRuntimeSourcePin,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaterializedArtifactSnapshot {
    pub id: ArtifactSnapshotId,
    pub media_type: String,
    pub content_digest: [u8; 32],
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

impl From<ArtifactSnapshotBlob> for MaterializedArtifactSnapshot {
    fn from(blob: ArtifactSnapshotBlob) -> Self {
        Self {
            id: blob.id,
            media_type: blob.media_type,
            content_digest: blob.content_digest,
            bytes: blob.bytes,
        }
    }
}

#[derive(Clone)]
pub struct RuntimeMemoryHandle(Arc<AssistantMemory>);

impl RuntimeMemoryHandle {
    pub async fn execute(&self, command: RuntimeMemoryCommand) -> anyhow::Result<MemoryResponse> {
        self.0.ensure_runtime_era().await?;
        match command {
            RuntimeMemoryCommand::Recall { query, limit } => Ok(MemoryResponse::Recall {
                batch: self.0.recall_scopes(query, vec![Scope::Personal], limit)?,
            }),
        }
    }

    /// Clear canonical chat sources only while no unresolved memory job or
    /// pinned memory evidence still references `session_id`.
    pub(crate) async fn clear_chat_session_data(
        &self,
        store: &RuntimeStore,
        session_id: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!session_id.trim().is_empty(), "session_id must not be empty");
        anyhow::ensure!(
            std::ptr::eq(store.state(), self.0.runtime_state.as_ref()),
            "runtime store and memory capability do not share the same durable state"
        );
        self.0.ensure_runtime_era().await?;
        let _session_guard = self.0.scoped_gates.lock_scope(session_gate_key(session_id)).await;
        let has_pending_source = self
            .0
            .scan_jobs()?
            .into_iter()
            .any(|(_, job)| job.session_id == session_id && is_unresolved_state(job.state));
        anyhow::ensure!(
            !has_pending_source,
            "session `{session_id}` has a pending memory job; canonical conversation and tool sources were preserved"
        );
        let has_pinned_source = !self
            .0
            .runtime_state
            .scan_prefix(
                NS_EVIDENCE_SOURCES_BY_SESSION,
                evidence_source_session_prefix(session_id),
                1,
            )?
            .is_empty();
        anyhow::ensure!(
            !has_pinned_source,
            "session `{session_id}` has retained memory evidence; purge its evidence records before clearing their canonical conversation and tool sources"
        );
        store.clear_chat_session_data_unchecked(session_id).await
    }
}

#[derive(Default)]
pub(crate) struct MemoryScopeGates {
    gates: Mutex<BTreeMap<String, Weak<Mutex<()>>>>,
}

impl MemoryScopeGates {
    async fn lock_scope(&self, key: String) -> OwnedMutexGuard<()> {
        let gate = {
            let mut gates = self.gates.lock().await;
            gates.retain(|_, gate| gate.strong_count() > 0);
            if let Some(gate) = gates.get(&key).and_then(Weak::upgrade) {
                gate
            } else {
                let gate = Arc::new(Mutex::new(()));
                gates.insert(key, Arc::downgrade(&gate));
                gate
            }
        };
        gate.lock_owned().await
    }

    pub(crate) async fn lock_evidence(&self, evidence_id: EvidenceId) -> OwnedMutexGuard<()> {
        self.lock_scope(evidence_gate_key(evidence_id)).await
    }
}

pub struct AssistantMemory {
    memory: Arc<MemoryDatabase>,
    runtime_state: Arc<StateStore>,
    era_ready: OnceCell<()>,
    scoped_gates: Arc<MemoryScopeGates>,
    pipeline_gate: Mutex<()>,
    pipeline_worker: Option<MemoryPipelineWorker>,
}

impl AssistantMemory {
    pub fn new(memory: Arc<MemoryDatabase>, runtime_state: Arc<StateStore>) -> Self {
        Self {
            memory,
            runtime_state,
            era_ready: OnceCell::new(),
            scoped_gates: Arc::new(MemoryScopeGates::default()),
            pipeline_gate: Mutex::new(()),
            pipeline_worker: None,
        }
    }

    #[cfg(any(test, feature = "feature-memory"))]
    pub(crate) fn with_inference(
        memory: Arc<MemoryDatabase>,
        runtime: Arc<RuntimeStore>,
        inference: Arc<dyn MemoryInference>,
    ) -> Self {
        let runtime_state = runtime.shared_state();
        let scoped_gates = Arc::new(MemoryScopeGates::default());
        let pipeline_worker = MemoryPipelineWorker::new(
            Arc::clone(&memory),
            runtime,
            inference,
            Arc::clone(&scoped_gates),
        );
        Self {
            memory,
            runtime_state,
            era_ready: OnceCell::new(),
            scoped_gates,
            pipeline_gate: Mutex::new(()),
            pipeline_worker: Some(pipeline_worker),
        }
    }

    pub fn runtime_handle(self: &Arc<Self>) -> RuntimeMemoryHandle {
        RuntimeMemoryHandle(Arc::clone(self))
    }

    async fn ensure_runtime_era(&self) -> anyhow::Result<()> {
        self.era_ready
            .get_or_try_init(|| async {
                reconcile_runtime_memory_era(
                    &self.runtime_state,
                    &self.memory.era_id().to_string(),
                )?;
                Ok::<(), anyhow::Error>(())
            })
            .await?;
        Ok(())
    }

    async fn lock_scopes(
        &self,
        keys: impl IntoIterator<Item = String>,
    ) -> Vec<OwnedMutexGuard<()>> {
        let mut keys = keys.into_iter().collect::<BTreeSet<_>>();
        let mut guards = Vec::with_capacity(keys.len());
        while let Some(key) = keys.pop_first() {
            guards.push(self.scoped_gates.lock_scope(key).await);
        }
        guards
    }

    #[cfg(test)]
    pub(crate) async fn enqueue_turn_job(
        &self,
        session_id: &str,
        run_id: &str,
        user_text: &str,
        outcome: TerminalTurnOutcome,
        tool_outcome_ids: Vec<String>,
    ) -> anyhow::Result<EvidenceId> {
        anyhow::ensure!(!session_id.trim().is_empty(), "session_id must not be empty");
        anyhow::ensure!(!run_id.trim().is_empty(), "run_id must not be empty");
        anyhow::ensure!(!user_text.trim().is_empty(), "user evidence must not be empty");
        self.ensure_runtime_era().await?;
        let _session_guard = self.scoped_gates.lock_scope(session_gate_key(session_id)).await;
        if let Some((_, existing)) = get_job(&self.runtime_state, run_id)? {
            return Ok(existing.evidence_id);
        }
        let recalled = self.memory.begin_turn_recall(
            OperationContext {
                id: deterministic_operation_id(b"miumiu.assistant-memory.begin.v1\0", run_id),
                actor: Actor::User,
            },
            NewEvidence {
                class: EvidenceClass::UserAssertion,
                scope: Scope::Personal,
                temporal: TemporalFacts::observed_at(mmdb::now_ms()),
                lifecycle: EvidenceLifecycle::Direct,
                text: bounded_native_source_text(user_text),
            },
            RecallQuery {
                text: bounded_native_text(user_text, MAX_NATIVE_RECALL_QUERY_BYTES, "recall query"),
                scopes: vec![Scope::Personal],
                valid_at_ms: None,
                limit: DEFAULT_RECALL_CANDIDATES,
            },
        )?;
        {
            let _evidence_guard = self.scoped_gates.lock_evidence(recalled.evidence.id).await;
            if let Some(source) = RuntimeStore::conversation_source(
                &self.runtime_state,
                session_id,
                run_id,
                &format!("{run_id}:0"),
            )? {
                if source.bytes == user_text.as_bytes() {
                    pin_runtime_source_snapshot(&self.runtime_state, recalled.evidence.id, source)?;
                }
            }
        }
        let job = DurableMemoryJob {
            schema_version: JOB_SCHEMA_VERSION,
            job_id: deterministic_job_id(run_id),
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
            memory_era_id: self.memory.era_id(),
            state: MemoryOutboxJobState::PendingProcessing,
            pipeline_attempts: 0,
            next_attempt_at_ms: None,
            dead_letter_reason: None,
            evidence_id: recalled.evidence.id,
            recall_case_id: recalled.recall.case_id,
            terminal_outcome: outcome,
            tool_outcome_ids,
            pipeline: serde_json::to_value(DurablePipelineState::new(source_job_id_for_run(
                run_id,
            )))?,
        };
        self.runtime_state.apply(
            NS_OUTBOX,
            vec![StateMutation::Put {
                key: job_key(run_id),
                value: serde_json::to_value(job)?,
                expected_revision: Some(0),
            }],
        )?;
        Ok(recalled.evidence.id)
    }

    pub async fn execute_operator(
        &self,
        command: OperatorMemoryCommand,
    ) -> anyhow::Result<MemoryResponse> {
        self.ensure_runtime_era().await?;
        match command {
            OperatorMemoryCommand::Recall { query, limit } => Ok(MemoryResponse::Recall {
                batch: self.recall_scopes(query, vec![Scope::Personal], limit)?,
            }),
            OperatorMemoryCommand::RememberUserClaim {
                operation_id,
                domain,
                evidence_text,
                proposition,
                observed_at_ms,
            } => {
                let receipt = self.memory.remember_user_claim(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::User,
                    },
                    RememberUserClaim {
                        domain: domain.native(),
                        scope: Scope::Personal,
                        temporal: TemporalFacts::observed_at(observed_at_ms),
                        evidence_text,
                        proposition,
                    },
                )?;
                Ok(MemoryResponse::Remembered {
                    evidence_id: receipt.evidence.id,
                    evidence_revision: receipt.evidence.availability_revision,
                    claim_id: receipt.claim.id,
                    claim_revision: receipt.claim.revision,
                })
            }
            OperatorMemoryCommand::Inspect { record, revision } => {
                if let Some(revision) = revision {
                    anyhow::ensure!(revision > 0, "revision must be positive");
                }
                let selector = revision
                    .map(RevisionSelector::Exact)
                    .unwrap_or(RevisionSelector::Head);
                let inspected = self
                    .memory
                    .inspect(record, selector)?
                    .ok_or_else(|| anyhow::anyhow!("memory record not found: {record:?}"))?;
                Ok(MemoryResponse::Inspected {
                    record: Box::new(inspected),
                })
            }
            OperatorMemoryCommand::CorrectUserClaim {
                operation_id,
                claim_id,
                expected_revision,
                evidence_text,
                replacement_proposition,
                observed_at_ms,
            } => {
                anyhow::ensure!(expected_revision > 0, "expected revision must be positive");
                let receipt = self.memory.correct_user_claim(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::User,
                    },
                    CorrectUserClaim {
                        target: claim_id,
                        expected_revision,
                        temporal: TemporalFacts::observed_at(observed_at_ms),
                        evidence_text,
                        replacement_proposition,
                    },
                )?;
                Ok(MemoryResponse::Corrected {
                    correction_evidence_id: receipt.evidence.id,
                    superseded_claim_id: claim_id,
                    superseded_claim_revision: receipt.superseded.revision,
                    replacement_claim_id: receipt.replacement.id,
                    replacement_claim_revision: receipt.replacement.revision,
                    supersedes_relation_id: receipt.supersedes_relation.id,
                    supersedes_relation_revision: receipt.supersedes_relation.revision,
                    invalidation_count: receipt.invalidated.len(),
                })
            }
            OperatorMemoryCommand::Retract {
                record,
                expected_revision,
            } => {
                anyhow::ensure!(expected_revision > 0, "expected revision must be positive");
                let operation_payload = serde_json::to_string(&(record, expected_revision))?;
                let receipt = self.memory.retract(
                    OperationContext {
                        id: deterministic_operation_id(
                            b"miumiu.assistant-memory.retract.v1\0",
                            &operation_payload,
                        ),
                        actor: Actor::Operator,
                    },
                    record,
                    expected_revision,
                )?;
                Ok(MemoryResponse::Retraction {
                    record,
                    revision: receipt.target.revision,
                })
            }
            OperatorMemoryCommand::PreviewPurge { selector } => {
                let PurgeSelector::Record { record } = selector;
                let preview = self.memory.preview_purge(Actor::Operator, record)?;
                let token = encode_token(&preview.token);
                let response = MemoryResponse::PurgePreview {
                    preview_token: token.clone(),
                    target: preview.target,
                    payloads_to_make_unavailable: preview.payloads_to_make_unavailable,
                    invalidation_count: preview.invalidations.len(),
                    expires_at_ms: preview.expires_at_ms,
                };
                self.runtime_state.put(
                    NS_PURGE_PREVIEWS,
                    token.as_bytes(),
                    serde_json::to_value(preview)?,
                )?;
                Ok(response)
            }
            OperatorMemoryCommand::ConfirmPurge { preview_token } => {
                anyhow::ensure!(
                    !preview_token.trim().is_empty(),
                    "purge preview token must not be empty"
                );
                let stored_preview = self
                    .runtime_state
                    .get(NS_PURGE_PREVIEWS, preview_token.as_bytes())?
                    .ok_or_else(|| anyhow::anyhow!("unknown or expired purge preview token"))?;
                let preview: NativePurgePreview = serde_json::from_value(stored_preview.value)?;
                let evidence_gates = std::iter::once(preview.target)
                    .chain(preview.invalidations.iter().map(|entry| entry.record))
                    .filter_map(|record| match record {
                        RecordRef::Evidence(id) => Some(evidence_gate_key(id)),
                        _ => None,
                    });
                let _evidence_guards = self.lock_scopes(evidence_gates).await;
                let receipt = self.memory.commit_purge(
                    OperationContext {
                        id: deterministic_operation_id(
                            b"miumiu.assistant-memory.purge.v1\0",
                            &preview_token,
                        ),
                        actor: Actor::Operator,
                    },
                    preview,
                )?;
                let mut cleanup = vec![NamespacedStateMutation::new(
                    NS_PURGE_PREVIEWS,
                    StateMutation::Delete {
                        key: preview_token.as_bytes().to_vec(),
                        expected_revision: Some(stored_preview.revision),
                    },
                )];
                cleanup.extend(purge_cleanup(&self.runtime_state, &receipt)?);
                self.runtime_state.apply_namespaced(cleanup)?;
                Ok(MemoryResponse::PurgeCommitted {
                    target: receipt.target.record,
                    invalidated_count: receipt.invalidated.len(),
                    payloads_made_unavailable: receipt.payloads_made_unavailable,
                })
            }
            OperatorMemoryCommand::ListUnresolvedJobs { limit } => {
                Ok(MemoryResponse::OutboxJobs {
                    jobs: self.list_outbox_jobs(limit, false)?,
                })
            }
            OperatorMemoryCommand::ListDeadLetterJobs { limit } => {
                Ok(MemoryResponse::OutboxJobs {
                    jobs: self.list_outbox_jobs(limit, true)?,
                })
            }
            OperatorMemoryCommand::RetryDeadLetterJob {
                operation_id,
                run_id,
                expected_revision,
            } => self.mutate_dead_letter_job(
                operation_id,
                run_id,
                expected_revision,
                OutboxOperatorAction::Retry,
            ),
            OperatorMemoryCommand::DiscardDeadLetterJob {
                operation_id,
                run_id,
                expected_revision,
            } => self.mutate_dead_letter_job(
                operation_id,
                run_id,
                expected_revision,
                OutboxOperatorAction::Discard,
            ),
            OperatorMemoryCommand::ListProposals { queue, limit } => {
                anyhow::ensure!(limit > 0, "proposal list limit must be positive");
                anyhow::ensure!(
                    limit <= MAX_OPERATOR_LIST_LIMIT,
                    "proposal list limit exceeds {MAX_OPERATOR_LIST_LIMIT}"
                );
                let proposals = match queue {
                    ProposalQueue::All => self.memory.list_proposals(limit)?,
                    ProposalQueue::PendingReview => self.memory.list_pending_proposals(limit)?,
                    ProposalQueue::AwaitingAdjudication => {
                        self.memory.list_awaiting_adjudication(limit)?
                    }
                };
                let entries = proposals
                    .into_iter()
                    .map(|proposal| {
                        Ok(ProposalQueueEntry {
                            latest_review: self.memory.latest_proposal_review(proposal.id)?,
                            proposal,
                        })
                    })
                    .collect::<Result<Vec<_>, mmdb::native_memory::MemoryError>>()?;
                Ok(MemoryResponse::Proposals { queue, entries })
            }
            OperatorMemoryCommand::AdjudicateProposal {
                operation_id,
                proposal_id,
                expected_proposal_revision,
                review_case_id,
                expected_review_revision,
                decision,
            } => {
                anyhow::ensure!(
                    expected_proposal_revision > 0,
                    "expected proposal revision must be positive"
                );
                anyhow::ensure!(
                    expected_review_revision > 0,
                    "expected review revision must be positive"
                );
                let receipt = self.memory.adjudicate_proposal(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::Operator,
                    },
                    ProposalAdjudication {
                        proposal_id,
                        expected_proposal_revision,
                        review_case_id,
                        expected_review_revision,
                        decision,
                        authority: AdjudicationAuthority::ExplicitOperator,
                    },
                )?;
                Ok(MemoryResponse::ProposalAdjudicated { receipt })
            }
            OperatorMemoryCommand::RecordRecallFeedback {
                operation_id,
                recall_case_id,
                recall_case_revision,
                candidate,
                kind,
            } => {
                anyhow::ensure!(
                    recall_case_revision > 0,
                    "recall case revision must be positive"
                );
                if let Some(candidate) = candidate {
                    anyhow::ensure!(candidate.revision > 0, "candidate revision must be positive");
                }
                let feedback = self.memory.record_recall_feedback(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::Operator,
                    },
                    NewRecallFeedback {
                        recall_case_id,
                        recall_case_revision,
                        candidate,
                        kind,
                    },
                )?;
                Ok(MemoryResponse::RecallFeedbackRecorded { feedback })
            }
            OperatorMemoryCommand::CreateArtifactCollection {
                operation_id,
                label,
            } => {
                let receipt = self.memory.create_artifact_collection(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::Operator,
                    },
                    NewArtifactCollection { label },
                )?;
                Ok(MemoryResponse::ArtifactCollectionCreated { receipt })
            }
            OperatorMemoryCommand::RecallArtifactCollection {
                query,
                collection_id,
                limit,
            } => Ok(MemoryResponse::Recall {
                batch: self.recall_scopes(query, vec![Scope::Artifact(collection_id.0)], limit)?,
            }),
            OperatorMemoryCommand::ImportArtifactSnapshot {
                operation_id,
                collection_id,
                expected_collection_revision,
                observed_at_ms,
                media_type,
                bytes,
            } => {
                anyhow::ensure!(
                    expected_collection_revision > 0,
                    "expected collection revision must be positive"
                );
                let receipt = self.memory.import_artifact_snapshot(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::Operator,
                    },
                    NewArtifactSnapshot {
                        collection_id,
                        expected_collection_revision,
                        temporal: TemporalFacts::observed_at(observed_at_ms),
                        media_type,
                        bytes,
                    },
                )?;
                Ok(MemoryResponse::ArtifactSnapshotImported { receipt })
            }
            OperatorMemoryCommand::CreateArtifactPassages {
                operation_id,
                snapshot_id,
                expected_snapshot_revision,
                passages,
            } => {
                anyhow::ensure!(
                    expected_snapshot_revision > 0,
                    "expected snapshot revision must be positive"
                );
                let receipt = self.memory.create_artifact_passages(
                    OperationContext {
                        id: operation_id,
                        actor: Actor::Operator,
                    },
                    NewArtifactPassageBatch {
                        snapshot_id,
                        expected_snapshot_revision,
                        passages,
                    },
                )?;
                Ok(MemoryResponse::ArtifactPassagesCreated { receipt })
            }
            OperatorMemoryCommand::MaterializeArtifactSnapshot { snapshot_id } => {
                let blob = self
                    .memory
                    .materialize_artifact_snapshot(snapshot_id)?
                    .map(Into::into);
                Ok(MemoryResponse::ArtifactSnapshotMaterialized { blob })
            }
            OperatorMemoryCommand::ResolveEvidenceSource { evidence_id } => {
                let _evidence_guard = self.scoped_gates.lock_evidence(evidence_id).await;
                let (pin, bytes) =
                    resolve_evidence(&self.memory, &self.runtime_state, evidence_id)?;
                Ok(MemoryResponse::EvidenceSourceResolved { pin, bytes })
            }
        }
    }

    fn scan_jobs(&self) -> anyhow::Result<Vec<(StateEntry, DurableMemoryJob)>> {
        self.runtime_state
            .scan_prefix(NS_OUTBOX, JOB_KEY_PREFIX, usize::MAX)?
            .into_iter()
            .map(parse_job)
            .collect()
    }

    fn list_outbox_jobs(
        &self,
        limit: usize,
        dead_letters_only: bool,
    ) -> anyhow::Result<Vec<MemoryOutboxJob>> {
        anyhow::ensure!(limit > 0, "memory job list limit must be positive");
        anyhow::ensure!(
            limit <= MAX_DRAIN_BATCH,
            "memory job list limit exceeds {MAX_DRAIN_BATCH}"
        );
        Ok(self
            .scan_jobs()?
            .into_iter()
            .filter(|(_, job)| {
                if dead_letters_only {
                    job.state == MemoryOutboxJobState::DeadLetter
                } else {
                    is_unresolved_state(job.state)
                }
            })
            .take(limit)
            .map(|(entry, job)| memory_outbox_job(&job, entry.revision))
            .collect())
    }

    fn mutate_dead_letter_job(
        &self,
        operation_id: OperationId,
        run_id: String,
        expected_revision: u64,
        action: OutboxOperatorAction,
    ) -> anyhow::Result<MemoryResponse> {
        anyhow::ensure!(!run_id.trim().is_empty(), "run_id must not be empty");
        anyhow::ensure!(expected_revision > 0, "expected revision must be positive");
        if let Some(receipt) = get_outbox_operator_receipt(&self.runtime_state, operation_id)? {
            return response_from_outbox_operator_receipt(
                receipt,
                action,
                &run_id,
                expected_revision,
            );
        }

        let (job_entry, mut job) = get_job(&self.runtime_state, &run_id)?
            .ok_or_else(|| anyhow::anyhow!("memory outbox job not found"))?;
        anyhow::ensure!(
            job_entry.revision == expected_revision,
            "memory outbox revision conflict: expected {expected_revision}, found {}",
            job_entry.revision
        );
        anyhow::ensure!(
            job.state == MemoryOutboxJobState::DeadLetter,
            "only a dead-letter memory job can be retried or discarded"
        );

        let resulting_revision = expected_revision.saturating_add(1);
        match action {
            OutboxOperatorAction::Retry => {
                job.state = MemoryOutboxJobState::PendingProcessing;
                job.pipeline_attempts = 0;
                job.next_attempt_at_ms = None;
                job.dead_letter_reason = None;
            }
            OutboxOperatorAction::Discard => {
                job.state = MemoryOutboxJobState::Discarded;
                job.next_attempt_at_ms = None;
            }
        }
        let receipt = OutboxOperatorReceipt {
            schema_version: 1,
            operation_id,
            action,
            run_id: run_id.clone(),
            expected_revision,
            job: memory_outbox_job(&job, resulting_revision),
        };
        let mutations = vec![
            StateMutation::Put {
                key: job_entry.key,
                value: serde_json::to_value(&job)?,
                expected_revision: Some(expected_revision),
            },
            StateMutation::Put {
                key: op_key(operation_id),
                value: serde_json::to_value(&receipt)?,
                expected_revision: Some(0),
            },
        ];

        if let Err(error) = self.runtime_state.apply(NS_OUTBOX, mutations) {
            if let Some(winner) = get_outbox_operator_receipt(&self.runtime_state, operation_id)? {
                return response_from_outbox_operator_receipt(
                    winner,
                    action,
                    &run_id,
                    expected_revision,
                );
            }
            return Err(error.into());
        }
        response_from_outbox_operator_receipt(receipt, action, &run_id, expected_revision)
    }

    fn recall_scopes(
        &self,
        query: String,
        scopes: Vec<Scope>,
        limit: usize,
    ) -> anyhow::Result<MemoryRecallBatch> {
        anyhow::ensure!(!query.trim().is_empty(), "recall query must not be empty");
        anyhow::ensure!(limit > 0, "recall limit must be positive");
        anyhow::ensure!(
            limit <= DEFAULT_RECALL_CANDIDATES,
            "recall limit must not exceed {DEFAULT_RECALL_CANDIDATES}"
        );
        let recalled = self.memory.recall(RecallQuery {
            text: query,
            scopes,
            valid_at_ms: None,
            limit,
        })?;
        let recall_case = self
            .memory
            .inspect_recall_case(recalled.case_id)?
            .ok_or_else(|| anyhow::anyhow!("new recall case is unavailable"))?;
        Ok(MemoryRecallBatch {
            case_id: recalled.case_id,
            case_revision: recall_case.revision,
            citations: recalled
                .citations
                .into_iter()
                .map(|citation| memory_citation_from_native(citation, &self.runtime_state))
                .collect::<anyhow::Result<Vec<_>>>()?,
        })
    }

    pub async fn drain(&self, timeout: Duration) -> anyhow::Result<DrainReport> {
        self.ensure_runtime_era().await?;
        let started = Instant::now();
        let _pipeline_guard = if timeout.is_zero() {
            match self.pipeline_gate.try_lock() {
                Ok(guard) => guard,
                Err(_) => return self.busy_drain_report(timeout),
            }
        } else {
            match tokio::time::timeout(timeout, self.pipeline_gate.lock()).await {
                Ok(guard) => guard,
                Err(_) => return self.busy_drain_report(timeout),
            }
        };

        let now_ms = mmdb::now_ms();
        let mut due_run_ids: Vec<String> = self
            .scan_jobs()?
            .into_iter()
            .filter(|(_, job)| is_job_due(job, now_ms))
            .map(|(_, job)| job.run_id)
            .collect();
        let initial_has_more = due_run_ids.len() > MAX_DRAIN_BATCH;
        due_run_ids.truncate(MAX_DRAIN_BATCH);
        let accepted_jobs = due_run_ids.len();
        let mut deadline_exhausted = initial_has_more || (timeout.is_zero() && accepted_jobs > 0);

        if !timeout.is_zero() && self.pipeline_worker.is_some() {
            for run_id in &due_run_ids {
                let Some(remaining) = timeout.checked_sub(started.elapsed()) else {
                    deadline_exhausted = true;
                    break;
                };
                match tokio::time::timeout(remaining, self.process_pipeline_if_needed(run_id)).await
                {
                    Ok(result) => result?,
                    Err(_) => {
                        if let Some((entry, current)) = get_job(&self.runtime_state, run_id)? {
                            if matches!(
                                current.state,
                                MemoryOutboxJobState::PendingProcessing
                                    | MemoryOutboxJobState::Retryable
                            ) {
                                self.retry_processing_job(
                                    entry,
                                    current,
                                    DeadLetterReason::PipelineTimeoutsExhausted,
                                )?;
                            }
                        }
                        deadline_exhausted = true;
                        break;
                    }
                }
            }
        }

        let after_ms = mmdb::now_ms();
        let after_jobs = self.scan_jobs()?;
        let mut completed_jobs = 0;
        let mut retired_jobs = 0;
        let mut pending_jobs = 0;
        let mut has_due_after = false;
        for (_, job) in after_jobs {
            if is_unresolved_state(job.state) {
                pending_jobs += 1;
            }
            if is_job_due(&job, after_ms) {
                has_due_after = true;
            }
            if due_run_ids.iter().any(|run_id| run_id == &job.run_id) {
                if job.state == MemoryOutboxJobState::Completed {
                    completed_jobs += 1;
                }
                if matches!(
                    job.state,
                    MemoryOutboxJobState::Completed
                        | MemoryOutboxJobState::DeadLetter
                        | MemoryOutboxJobState::Discarded
                ) {
                    retired_jobs += 1;
                }
            }
        }
        let fully_drained = pending_jobs == 0;
        Ok(DrainReport {
            accepted_jobs,
            completed_jobs,
            pending_jobs,
            fully_drained,
            blocked: !fully_drained,
            timed_out: deadline_exhausted || has_due_after,
            requested_timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
            durability: OutboxDurability::Durable,
            retired_jobs,
        })
    }

    fn busy_drain_report(&self, timeout: Duration) -> anyhow::Result<DrainReport> {
        let pending_jobs = self
            .scan_jobs()?
            .into_iter()
            .filter(|(_, job)| is_unresolved_state(job.state))
            .count();
        Ok(DrainReport {
            accepted_jobs: 0,
            completed_jobs: 0,
            pending_jobs,
            fully_drained: pending_jobs == 0,
            blocked: pending_jobs > 0,
            timed_out: true,
            requested_timeout_ms: timeout.as_millis().min(u64::MAX as u128) as u64,
            durability: OutboxDurability::Durable,
            retired_jobs: 0,
        })
    }

    async fn process_pipeline_if_needed(&self, run_id: &str) -> anyhow::Result<()> {
        let Some(worker) = self.pipeline_worker.as_ref() else {
            return Ok(());
        };
        let Some((mut job_entry, mut durable_job)) = get_job(&self.runtime_state, run_id)? else {
            return Ok(());
        };
        if !is_job_due(&durable_job, mmdb::now_ms()) {
            return Ok(());
        }
        if validate_job_identity(&durable_job, run_id, self.memory.era_id()).is_err() {
            return self.dead_letter_job(
                job_entry,
                durable_job,
                DeadLetterReason::InvalidJobIdentity,
            );
        }
        let mut pipeline_state = match DurablePipelineState::from_value(&durable_job.pipeline) {
            Ok(state) => state,
            Err(_) => {
                return self.dead_letter_job(
                    job_entry,
                    durable_job,
                    DeadLetterReason::InvalidPipelineState,
                );
            }
        };
        let pipeline_job = PipelineJob::terminal(
            &durable_job.session_id,
            run_id,
            durable_job.evidence_id,
            durable_job.recall_case_id,
            durable_job.terminal_outcome.clone(),
            durable_job.tool_outcome_ids.clone(),
        );
        let processing = worker
            .process(&pipeline_job, &mut pipeline_state, |next| {
                durable_job.pipeline = serde_json::to_value(next)?;
                self.runtime_state.apply(
                    NS_OUTBOX,
                    vec![StateMutation::Put {
                        key: job_entry.key.clone(),
                        value: serde_json::to_value(&durable_job)?,
                        expected_revision: Some(job_entry.revision),
                    }],
                )?;
                let (next_entry, next_job) = get_job(&self.runtime_state, run_id)?
                    .ok_or_else(|| anyhow::anyhow!("memory job disappeared after checkpoint"))?;
                job_entry = next_entry;
                durable_job = next_job;
                Ok(())
            })
            .await;

        match processing {
            Ok(()) => {
                durable_job.pipeline = serde_json::to_value(&pipeline_state)?;
                durable_job.state = MemoryOutboxJobState::Completed;
                durable_job.next_attempt_at_ms = None;
                self.put_job(job_entry, durable_job)
            }
            Err(error) => {
                tracing::warn!(run_id, "memory proposal pipeline attempt failed: {error}");
                let Some((entry, current)) = get_job(&self.runtime_state, run_id)? else {
                    return Ok(());
                };
                if matches!(
                    current.state,
                    MemoryOutboxJobState::PendingProcessing | MemoryOutboxJobState::Retryable
                ) {
                    self.retry_processing_job(
                        entry,
                        current,
                        DeadLetterReason::PipelineAttemptsExhausted,
                    )
                } else {
                    Ok(())
                }
            }
        }
    }

    fn put_job(&self, entry: StateEntry, job: DurableMemoryJob) -> anyhow::Result<()> {
        self.runtime_state.apply(
            NS_OUTBOX,
            vec![StateMutation::Put {
                key: entry.key,
                value: serde_json::to_value(job)?,
                expected_revision: Some(entry.revision),
            }],
        )?;
        Ok(())
    }

    fn dead_letter_job(
        &self,
        entry: StateEntry,
        mut job: DurableMemoryJob,
        reason: DeadLetterReason,
    ) -> anyhow::Result<()> {
        job.state = MemoryOutboxJobState::DeadLetter;
        job.next_attempt_at_ms = None;
        job.dead_letter_reason = Some(reason);
        self.put_job(entry, job)
    }

    fn retry_processing_job(
        &self,
        entry: StateEntry,
        mut job: DurableMemoryJob,
        exhausted_reason: DeadLetterReason,
    ) -> anyhow::Result<()> {
        job.pipeline_attempts = job.pipeline_attempts.saturating_add(1);
        if job.pipeline_attempts >= MAX_PIPELINE_ATTEMPTS {
            return self.dead_letter_job(entry, job, exhausted_reason);
        }
        job.state = MemoryOutboxJobState::Retryable;
        let backoff_ms = 1_000_i64.saturating_mul(1_i64 << (job.pipeline_attempts - 1).min(8));
        job.next_attempt_at_ms = Some(mmdb::now_ms().saturating_add(backoff_ms));
        job.dead_letter_reason = None;
        self.put_job(entry, job)
    }
}

fn job_key(run_id: &str) -> Vec<u8> {
    [JOB_KEY_PREFIX, run_id.as_bytes()].concat()
}

fn op_key(operation_id: OperationId) -> Vec<u8> {
    [OP_KEY_PREFIX, operation_id.to_string().as_bytes()].concat()
}

fn is_unresolved_state(state: MemoryOutboxJobState) -> bool {
    !matches!(
        state,
        MemoryOutboxJobState::Completed | MemoryOutboxJobState::Discarded
    )
}

fn is_job_due(job: &DurableMemoryJob, now_ms: i64) -> bool {
    job.state == MemoryOutboxJobState::PendingProcessing
        || (job.state == MemoryOutboxJobState::Retryable
            && job.next_attempt_at_ms.is_none_or(|retry_at| retry_at <= now_ms))
}

fn parse_job(entry: StateEntry) -> anyhow::Result<(StateEntry, DurableMemoryJob)> {
    let schema_version = entry
        .value
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64);
    anyhow::ensure!(
        schema_version == Some(u64::from(JOB_SCHEMA_VERSION)),
        "unsupported memory job schema"
    );
    let job = serde_json::from_value(entry.value.clone())?;
    Ok((entry, job))
}

fn get_job(
    state: &StateStore,
    run_id: &str,
) -> anyhow::Result<Option<(StateEntry, DurableMemoryJob)>> {
    state
        .get(NS_OUTBOX, job_key(run_id))?
        .map(parse_job)
        .transpose()
}

fn memory_outbox_job(job: &DurableMemoryJob, outbox_revision: u64) -> MemoryOutboxJob {
    MemoryOutboxJob {
        job_id: job.job_id.clone(),
        run_id: job.run_id.clone(),
        session_id: job.session_id.clone(),
        state: job.state,
        outbox_revision,
        boundary_attempts: 0,
        pipeline_attempts: job.pipeline_attempts,
        next_attempt_at_ms: job.next_attempt_at_ms,
        dead_letter_reason: job.dead_letter_reason,
    }
}

fn get_outbox_operator_receipt(
    state: &StateStore,
    operation_id: OperationId,
) -> anyhow::Result<Option<OutboxOperatorReceipt>> {
    state
        .get(NS_OUTBOX, op_key(operation_id))?
        .map(|entry| serde_json::from_value(entry.value).map_err(Into::into))
        .transpose()
}

fn response_from_outbox_operator_receipt(
    receipt: OutboxOperatorReceipt,
    expected_action: OutboxOperatorAction,
    expected_run_id: &str,
    expected_revision: u64,
) -> anyhow::Result<MemoryResponse> {
    anyhow::ensure!(
        receipt.schema_version == 1
            && receipt.action == expected_action
            && receipt.run_id == expected_run_id
            && receipt.expected_revision == expected_revision,
        "memory outbox operation id was already used for a different command"
    );
    Ok(match receipt.action {
        OutboxOperatorAction::Retry => MemoryResponse::OutboxJobRetried {
            operation_id: receipt.operation_id,
            job: receipt.job,
        },
        OutboxOperatorAction::Discard => MemoryResponse::OutboxJobDiscarded {
            operation_id: receipt.operation_id,
            job: receipt.job,
        },
    })
}

fn session_gate_key(session_id: &str) -> String {
    format!("session:{session_id}")
}

fn evidence_gate_key(evidence_id: EvidenceId) -> String {
    format!("evidence:{evidence_id}")
}

fn validate_job_identity(
    job: &DurableMemoryJob,
    run_id: &str,
    memory_era_id: mmdb::native_memory::EraId,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        job.schema_version == JOB_SCHEMA_VERSION,
        "unsupported memory job schema"
    );
    anyhow::ensure!(job.run_id == run_id, "memory job identifies a different run");
    anyhow::ensure!(
        job.memory_era_id == memory_era_id,
        "memory job belongs to a different memory era"
    );
    anyhow::ensure!(
        job.job_id == deterministic_job_id(run_id),
        "memory job identifier is invalid"
    );
    Ok(())
}

fn deterministic_job_id(run_id: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"miumiu.assistant-memory.postprocess.v1\0");
    hasher.update(&(run_id.len() as u64).to_le_bytes());
    hasher.update(run_id.as_bytes());
    format!("memory-job-{}", hasher.finalize().to_hex())
}

fn deterministic_operation_id(domain: &[u8], payload: &str) -> OperationId {
    OperationId(deterministic_ulid(domain, &[payload.as_bytes()]))
}

mod base64_bytes {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub(super) fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

fn encode_token(token: &[u8; 32]) -> String {
    token.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;

    use crate::memory::inference::{
        DreamChange, DreamClaimDomain, DreamInput, DreamOutput, LawyerInput, LawyerOutput,
        LawyerVerdict, MemoryInference,
    };
    use crate::memory::sources::{evidence_source_pin, resolve_canonical_runtime_source};
    use crate::runtime::conversation::{ConversationItemContent, ConversationTurnRecord};
    use crate::runtime::run::RunKind;
    use crate::tools::types::{ToolEffectContract, ToolOutcome};

    struct ApprovingInference;
    struct HangingInference;

    fn open_test_state(path: impl AsRef<std::path::Path>) -> StateStore {
        StateStore::open_path(path, 0, &crate::runtime::store::runtime_store_format()).unwrap()
    }

    async fn op(system: &AssistantMemory, command: OperatorMemoryCommand) -> MemoryResponse {
        system.execute_operator(command).await.unwrap()
    }

    async fn enqueue_completed(
        system: &AssistantMemory,
        session: &str,
        run_id: &str,
        text: &str,
        tools: Vec<String>,
    ) -> EvidenceId {
        system
            .enqueue_turn_job(
                session,
                run_id,
                text,
                TerminalTurnOutcome::Completed {
                    committed_assistant_message_id: None,
                },
                tools,
            )
            .await
            .unwrap()
    }

    fn insert_test_job(
        state: &StateStore,
        memory: &MemoryDatabase,
        session_id: &str,
        run_id: &str,
        job_state: MemoryOutboxJobState,
        next_attempt_at_ms: Option<i64>,
        dead_letter_reason: Option<DeadLetterReason>,
    ) {
        let job = DurableMemoryJob {
            schema_version: JOB_SCHEMA_VERSION,
            job_id: deterministic_job_id(run_id),
            run_id: run_id.to_string(),
            session_id: session_id.to_string(),
            memory_era_id: memory.era_id(),
            state: job_state,
            pipeline_attempts: usize::from(job_state == MemoryOutboxJobState::Retryable) as u32,
            next_attempt_at_ms,
            dead_letter_reason,
            evidence_id: EvidenceId::new(),
            recall_case_id: RecallCaseId::new(),
            terminal_outcome: TerminalTurnOutcome::Completed {
                committed_assistant_message_id: None,
            },
            tool_outcome_ids: Vec::new(),
            pipeline: serde_json::to_value(DurablePipelineState::new(source_job_id_for_run(
                run_id,
            )))
            .unwrap(),
        };
        state
            .put(NS_OUTBOX, job_key(run_id), serde_json::to_value(job).unwrap())
            .unwrap();
    }

    #[async_trait]
    impl MemoryInference for ApprovingInference {
        async fn dream(&self, input: &DreamInput) -> anyhow::Result<DreamOutput> {
            let source = input
                .evidence
                .iter()
                .find(|item| item.class == EvidenceClass::UserAssertion)
                .unwrap();
            Ok(DreamOutput {
                changes: vec![DreamChange::CreateClaim {
                    draft: input.draft_tokens[0].clone(),
                    domain: DreamClaimDomain::UserPreference,
                    proposition: "The user prefers oolong tea".into(),
                    evidence: vec![source.token.clone()],
                }],
            })
        }

        async fn lawyer(&self, _input: &LawyerInput) -> anyhow::Result<LawyerOutput> {
            Ok(LawyerOutput {
                verdict: LawyerVerdict::Approve,
                findings: Vec::new(),
            })
        }
    }

    #[async_trait]
    impl MemoryInference for HangingInference {
        async fn dream(&self, _input: &DreamInput) -> anyhow::Result<DreamOutput> {
            std::future::pending::<anyhow::Result<DreamOutput>>().await
        }

        async fn lawyer(&self, _input: &LawyerInput) -> anyhow::Result<LawyerOutput> {
            std::future::pending::<anyhow::Result<LawyerOutput>>().await
        }
    }

    #[tokio::test]
    async fn oversized_user_text_uses_a_nonfatal_marked_native_projection() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let system = AssistantMemory::new(memory.clone(), store.shared_state());
        let exact = format!("CANONICAL_SOURCE_SENTINEL {}", "大🫖".repeat(160_000));
        assert!(exact.len() > mmdb::native_memory::MAX_EVIDENCE_TEXT_BYTES);
        store
            .upsert_conversation_turn(&ConversationTurnRecord::new(
                "session-1",
                "oversized-user",
                RunKind::Chat,
                &exact,
            ))
            .await
            .unwrap();

        let evidence_id = enqueue_completed(&system, "session-1", "oversized-user", &exact, Vec::new()).await;

        let projected = memory
            .inspect_evidence(evidence_id)
            .unwrap()
            .unwrap()
            .text
            .unwrap();
        assert!(projected.len() <= mmdb::native_memory::MAX_EVIDENCE_TEXT_BYTES);
        assert!(projected.contains("truncated for native evidence"));
        assert!(projected.contains(&format!("original_bytes={}", exact.len())));
        assert!(projected.is_char_boundary(projected.len()));

        let recalled = system
            .recall_scopes("CANONICAL_SOURCE_SENTINEL".to_string(), vec![Scope::Personal], 5)
            .unwrap();
        let source = recalled
            .citations
            .iter()
            .find(|citation| citation.evidence_ids.contains(&evidence_id))
            .unwrap()
            .evidence[0]
            .canonical_source
            .clone()
            .expect("citation should retain a canonical runtime source pin");
        assert_eq!(
            resolve_canonical_runtime_source(store.state(), &source).unwrap(),
            exact.as_bytes()
        );

        drop(system);
        drop(store);
        let reopened_store = RuntimeStore::open(temp.path().join("runtime")).unwrap();
        assert_eq!(
            resolve_canonical_runtime_source(reopened_store.state(), &source).unwrap(),
            exact.as_bytes()
        );
        let mut tampered = reopened_store
            .get_conversation_turn("session-1", "oversized-user")
            .await
            .unwrap()
            .unwrap();
        tampered.items[0].content = ConversationItemContent::UserMessage {
            text: "tampered".to_string(),
            attachments: Vec::new(),
        };
        reopened_store
            .upsert_conversation_turn(&tampered)
            .await
            .unwrap();
        assert!(resolve_canonical_runtime_source(reopened_store.state(), &source).is_err());
    }

    #[tokio::test]
    async fn purging_evidence_revokes_exact_runtime_source_resolution_across_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let memory_path = temp.path().join("memory");
        let runtime_path = temp.path().join("runtime");
        let memory = Arc::new(MemoryDatabase::create_context(&memory_path).unwrap());
        let store = Arc::new(RuntimeStore::open(&runtime_path).unwrap());
        let system = AssistantMemory::new(memory.clone(), store.shared_state());
        store
            .upsert_conversation_turn(&ConversationTurnRecord::new(
                "session-1",
                "purge-source",
                RunKind::Chat,
                "canonical private source",
            ))
            .await
            .unwrap();
        let evidence_id = enqueue_completed(
            &system,
            "session-1",
            "purge-source",
            "canonical private source",
            Vec::new(),
        )
        .await;
        assert!(matches!(op(&system, OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await, MemoryResponse::EvidenceSourceResolved { .. }));
        let MemoryResponse::PurgePreview { preview_token, .. } = op(
            &system,
            OperatorMemoryCommand::PreviewPurge { selector: PurgeSelector::Record { record: RecordRef::Evidence(evidence_id) } },
        ).await else { panic!("unexpected purge preview response") };
        drop(system);
        drop(memory);
        drop(store);

        let memory = Arc::new(MemoryDatabase::open_context(&memory_path).unwrap());
        let store = Arc::new(RuntimeStore::open(&runtime_path).unwrap());
        let reopened = AssistantMemory::new(memory.clone(), store.shared_state());
        op(&reopened, OperatorMemoryCommand::ConfirmPurge { preview_token }).await;

        assert!(reopened
            .execute_operator(OperatorMemoryCommand::ResolveEvidenceSource { evidence_id })
            .await
            .is_err());
        assert!(evidence_source_pin(store.state(), evidence_id).unwrap().is_none());
        assert!(store
            .state()
            .scan_prefix(
                NS_EVIDENCE_SOURCES_BY_SESSION,
                evidence_source_session_prefix("session-1"),
                1,
            )
            .unwrap()
            .is_empty());
        assert!(store
            .get_conversation_turn("session-1", "purge-source")
            .await
            .unwrap()
            .is_some());
        assert!(memory.inspect_evidence(evidence_id).unwrap().unwrap().text.is_none());
    }

    #[tokio::test]
    async fn zero_timeout_drain_is_bounded_and_independent_sessions_do_not_block() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let state = Arc::new(open_test_state(temp.path().join("runtime")));
        reconcile_runtime_memory_era(&state, &memory.era_id().to_string()).unwrap();
        for index in 0..(MAX_DRAIN_BATCH + 5) {
            insert_test_job(
                &state,
                &memory,
                "session-1",
                &format!("bounded-drain-{index:03}"),
                MemoryOutboxJobState::PendingProcessing,
                None,
                None,
            );
        }
        let system = Arc::new(AssistantMemory::new(memory, state));

        let report = system.drain(Duration::ZERO).await.unwrap();
        assert_eq!(report.accepted_jobs, MAX_DRAIN_BATCH);
        assert!(report.pending_jobs > MAX_DRAIN_BATCH);
        assert!(report.blocked && report.timed_out && !report.fully_drained);

        let held_session = system.scoped_gates.lock_scope(session_gate_key("session-a")).await;
        let same_session = tokio::time::timeout(
            Duration::from_millis(20),
            system.enqueue_turn_job(
                "session-a",
                "run-a",
                "remember alpha",
                TerminalTurnOutcome::Completed {
                    committed_assistant_message_id: None,
                },
                Vec::new(),
            ),
        )
        .await;
        assert!(same_session.is_err());

        tokio::time::timeout(
            Duration::from_secs(1),
            enqueue_completed(&system, "session-b", "run-b", "remember beta", Vec::new()),
        )
        .await
        .expect("an unrelated session must not wait for session-a");
        drop(held_session);
    }

    #[tokio::test]
    async fn first_operation_finishes_a_deferred_runtime_era_cutover() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let state = Arc::new(open_test_state(temp.path().join("runtime")));
        state
            .put(
                NS_RUNTIME_ERA,
                RUNTIME_ERA_KEY,
                serde_json::to_value(RuntimeMemoryEra {
                    schema_version: 1,
                    memory_era_id: "old-memory-era".to_string(),
                })
                .unwrap(),
            )
            .unwrap();
        state.put(NS_OUTBOX, b"job/old-run", json!({"oldEra": true})).unwrap();
        state
            .put("runtime.workflow_runs", b"workflow-1", json!({"status": "completed"}))
            .unwrap();

        let system = AssistantMemory::new(Arc::clone(&memory), Arc::clone(&state));
        let report = system.drain(Duration::ZERO).await.unwrap();

        assert!(report.fully_drained);
        assert!(state.get(NS_OUTBOX, b"job/old-run").unwrap().is_none());
        assert!(state.get("runtime.workflow_runs", b"workflow-1").unwrap().is_some());
        let marker: RuntimeMemoryEra = serde_json::from_value(
            state.get(NS_RUNTIME_ERA, RUNTIME_ERA_KEY).unwrap().unwrap().value,
        )
        .unwrap();
        assert_eq!(marker.memory_era_id, memory.era_id().to_string());
    }

    #[tokio::test]
    async fn blocked_retryable_and_dead_letter_jobs_never_starve_runnable_jobs() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let state = store.shared_state();
        reconcile_runtime_memory_era(&state, &memory.era_id().to_string()).unwrap();

        for index in 0..(MAX_DRAIN_BATCH * 3 + 1) {
            insert_test_job(
                &state,
                &memory,
                "a-session",
                &format!("a-blocked-{index:03}"),
                MemoryOutboxJobState::Retryable,
                Some(i64::MAX),
                None,
            );
        }
        for index in 0..(MAX_DRAIN_BATCH + 5) {
            insert_test_job(
                &state,
                &memory,
                "b-session",
                &format!("b-dead-letter-{index:03}"),
                MemoryOutboxJobState::DeadLetter,
                None,
                Some(DeadLetterReason::PipelineAttemptsExhausted),
            );
        }

        let system = Arc::new(AssistantMemory::with_inference(
            memory,
            store,
            Arc::new(ApprovingInference),
        ));
        let runnable_run = "z-runnable-after-blocked-head";
        enqueue_completed(&system, "z-session", runnable_run, "I prefer oolong tea", Vec::new()).await;

        let (wakeup_tx, wakeup_rx) = tokio::sync::mpsc::channel(1);
        let worker = tokio::spawn(crate::runtime::chat_runtime::memory_worker_loop(
            system, wakeup_rx,
        ));
        wakeup_tx.try_send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let (_, job) = get_job(&state, runnable_run).unwrap().unwrap();
                if job.state == MemoryOutboxJobState::Completed {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("blocked head and dead letters must not starve runnable jobs");
        worker.abort();
        let _ = worker.await;
    }

    #[tokio::test]
    async fn third_provider_timeout_and_unknown_pipeline_schema_park_as_dead_letter() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let hanging = AssistantMemory::with_inference(
            memory.clone(),
            store.clone(),
            Arc::new(HangingInference),
        );
        let timeout_run = "permanently-hung-dream";
        enqueue_completed(
            &hanging,
            "session-1",
            timeout_run,
            "remember a hanging inference turn",
            Vec::new(),
        )
        .await;

        let mut last_report = None;
        for attempt in 0..MAX_PIPELINE_ATTEMPTS {
            let report = hanging.drain(Duration::from_millis(50)).await.unwrap();
            assert!(report.timed_out);
            last_report = Some(report);
            if attempt + 1 < MAX_PIPELINE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(1_100 * (1_u64 << attempt))).await;
            }
        }
        assert_eq!(last_report.unwrap().retired_jobs, 1);
        let (_, job) = get_job(&store.shared_state(), timeout_run).unwrap().unwrap();
        assert_eq!(job.state, MemoryOutboxJobState::DeadLetter);
        assert_eq!(job.pipeline_attempts, MAX_PIPELINE_ATTEMPTS);
        assert_eq!(
            job.dead_letter_reason,
            Some(DeadLetterReason::PipelineTimeoutsExhausted)
        );

        let unknown_run = "unknown-pipeline-checkpoint";
        let approving = AssistantMemory::with_inference(
            memory,
            store.clone(),
            Arc::new(ApprovingInference),
        );
        enqueue_completed(&approving, "session-1", unknown_run, "remember unknown schema", Vec::new()).await;
        let (entry, _) = get_job(store.state(), unknown_run).unwrap().unwrap();
        let mut raw_job = entry.value;
        raw_job["pipeline"] = json!({"schemaVersion": 99, "payload": {}});
        store
            .state()
            .apply(
                NS_OUTBOX,
                vec![StateMutation::Put {
                    key: entry.key,
                    value: raw_job,
                    expected_revision: Some(entry.revision),
                }],
            )
            .unwrap();
        let report = approving.drain(Duration::from_secs(1)).await.unwrap();
        assert_eq!(report.retired_jobs, 1);
        let (_, parked) = get_job(store.state(), unknown_run).unwrap().unwrap();
        assert_eq!(parked.state, MemoryOutboxJobState::DeadLetter);
        assert_eq!(
            parked.dead_letter_reason,
            Some(DeadLetterReason::InvalidPipelineState)
        );
    }

    #[tokio::test]
    async fn operator_retry_discard_and_clear_guard_preserve_cas_idempotency_and_sources() {
        let temp = tempfile::tempdir().unwrap();
        let memory_path = temp.path().join("memory");
        let runtime_path = temp.path().join("runtime");
        let run_id = "operator-retry-dead-letter";
        let retry_op = OperationId::new();
        let discard_op = OperationId::new();
        let expected_revision;
        let expected_retried;

        {
            let memory = Arc::new(MemoryDatabase::create_context(&memory_path).unwrap());
            let store = Arc::new(RuntimeStore::open(&runtime_path).unwrap());
            let system = AssistantMemory::new(memory.clone(), store.shared_state());
            store
                .upsert_conversation_turn(&ConversationTurnRecord::new(
                    "session-1",
                    run_id,
                    RunKind::Chat,
                    "canonical discard source",
                ))
                .await
                .unwrap();
            store
                .record_tool_call_start(
                    "session-1",
                    run_id,
                    "tool-call-1",
                    "calendar.create",
                    &json!({"title": "Durable source"}),
                    ToolEffectContract::idempotent_write(),
                    crate::tools::types::MemoryExposureContract::none(),
                    true,
                )
                .await
                .unwrap();
            store
                .record_tool_call_end(
                    "tool-call-1",
                    r#"{"eventId":"event-1"}"#,
                    ToolOutcome::Succeeded,
                    None,
                )
                .await
                .unwrap();

            let evidence_id = enqueue_completed(
                &system,
                "session-1",
                run_id,
                "canonical discard source",
                vec!["tool-call-1".into()],
            )
            .await;
            for _ in 0..MAX_PIPELINE_ATTEMPTS {
                let (entry, job) = get_job(store.state(), run_id).unwrap().unwrap();
                system
                    .retry_processing_job(entry, job, DeadLetterReason::PipelineAttemptsExhausted)
                    .unwrap();
            }
            let (dead_entry, _) = get_job(store.state(), run_id).unwrap().unwrap();
            expected_revision = dead_entry.revision;

            let MemoryResponse::OutboxJobs { jobs } = system
                .execute_operator(OperatorMemoryCommand::ListDeadLetterJobs { limit: 8 })
                .await
                .unwrap()
            else {
                panic!("expected dead-letter jobs")
            };
            assert_eq!(jobs.len(), 1);
            assert_eq!(
                jobs[0].dead_letter_reason,
                Some(DeadLetterReason::PipelineAttemptsExhausted)
            );

            let MemoryResponse::OutboxJobRetried {
                operation_id,
                job: retried,
            } = system
                .execute_operator(OperatorMemoryCommand::RetryDeadLetterJob {
                    operation_id: retry_op,
                    run_id: run_id.into(),
                    expected_revision,
                })
                .await
                .unwrap()
            else {
                panic!("expected retry response")
            };
            assert_eq!(operation_id, retry_op);
            assert_eq!(retried.state, MemoryOutboxJobState::PendingProcessing);
            assert_eq!(retried.outbox_revision, expected_revision + 1);
            expected_retried = retried;

            let Err(stale) = system
                .execute_operator(OperatorMemoryCommand::RetryDeadLetterJob {
                    operation_id: OperationId::new(),
                    run_id: run_id.into(),
                    expected_revision,
                })
                .await
            else {
                panic!("stale retry unexpectedly succeeded");
            };
            assert!(stale.to_string().contains("revision conflict"));

            let system_arc = Arc::new(system);
            let runtime_handle = system_arc.runtime_handle();
            assert!(runtime_handle
                .clear_chat_session_data(&store, "session-1")
                .await
                .unwrap_err()
                .to_string()
                .contains("pending memory job"));

            let (entry, job) = get_job(store.state(), run_id).unwrap().unwrap();
            system_arc
                .dead_letter_job(entry, job, DeadLetterReason::InvalidPipelineState)
                .unwrap();
            let (dead_entry2, _) = get_job(store.state(), run_id).unwrap().unwrap();
            let MemoryResponse::OutboxJobDiscarded { job: discarded, .. } = system_arc
                .execute_operator(OperatorMemoryCommand::DiscardDeadLetterJob {
                    operation_id: discard_op,
                    run_id: run_id.into(),
                    expected_revision: dead_entry2.revision,
                })
                .await
                .unwrap()
            else {
                panic!("expected discard response")
            };
            assert_eq!(discarded.state, MemoryOutboxJobState::Discarded);
            assert!(system_arc
                .execute_operator(OperatorMemoryCommand::DiscardDeadLetterJob {
                    operation_id: discard_op,
                    run_id: run_id.into(),
                    expected_revision: dead_entry2.revision,
                })
                .await
                .is_ok());

            assert!(runtime_handle
                .clear_chat_session_data(&store, "session-1")
                .await
                .unwrap_err()
                .to_string()
                .contains("retained memory evidence"));
            let MemoryResponse::PurgePreview { preview_token, .. } = system_arc
                .execute_operator(OperatorMemoryCommand::PreviewPurge {
                    selector: PurgeSelector::Record {
                        record: RecordRef::Evidence(evidence_id),
                    },
                })
                .await
                .unwrap()
            else {
                panic!("expected purge preview")
            };
            system_arc
                .execute_operator(OperatorMemoryCommand::ConfirmPurge { preview_token })
                .await
                .unwrap();
            runtime_handle
                .clear_chat_session_data(&store, "session-1")
                .await
                .unwrap();
            let (_, retained_job) = get_job(store.state(), run_id).unwrap().unwrap();
            assert!(!serde_json::to_string(&retained_job)
                .unwrap()
                .contains("canonical discard source"));
            let op_receipt = store.state().get(NS_OUTBOX, op_key(discard_op)).unwrap().unwrap();
            assert!(!op_receipt.value.to_string().contains("canonical discard source"));
        }

        let memory = Arc::new(MemoryDatabase::open_context(&memory_path).unwrap());
        let state = Arc::new(open_test_state(&runtime_path));
        let reopened = AssistantMemory::new(memory, state);
        let MemoryResponse::OutboxJobRetried { job, .. } = reopened
            .execute_operator(OperatorMemoryCommand::RetryDeadLetterJob {
                operation_id: retry_op,
                run_id: run_id.into(),
                expected_revision,
            })
            .await
            .unwrap()
        else {
            panic!("expected idempotent reopened retry")
        };
        assert_eq!(job, expected_retried);
    }

    #[tokio::test]
    async fn durable_outbox_worker_checkpoints_review_and_completes_without_activation() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let system = AssistantMemory::with_inference(
            memory.clone(),
            store.clone(),
            Arc::new(ApprovingInference),
        );
        let run_id = "run-durable-pipeline";
        enqueue_completed(&system, "session-1", run_id, "I prefer oolong tea", Vec::new()).await;

        let report = system.drain(Duration::from_secs(5)).await.unwrap();
        assert_eq!(report.completed_jobs, 1);
        assert!(report.fully_drained);
        let (_, job) = get_job(store.state(), run_id).unwrap().unwrap();
        assert_eq!(job.state, MemoryOutboxJobState::Completed);
        let pipeline = DurablePipelineState::from_value(&job.pipeline).unwrap();
        assert_eq!(pipeline.stage(), crate::memory::pipeline::PipelineStage::Reviewed);
        let proposal = memory
            .proposal_by_source_job(source_job_id_for_run(run_id))
            .unwrap()
            .unwrap();
        assert_eq!(
            proposal.header.status,
            mmdb::native_memory::ProposalStatus::ReviewedApprove
        );
        assert!(memory
            .recall(RecallQuery {
                text: "user prefers oolong tea".into(),
                scopes: vec![Scope::Personal],
                valid_at_ms: None,
                limit: 25,
            })
            .unwrap()
            .citations
            .iter()
            .all(|citation| !matches!(citation.record, RecordRef::Claim(_))));
    }

    #[tokio::test]
    async fn operator_can_remember_inspect_correct_and_retry_retraction() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let system = AssistantMemory::new(
            Arc::clone(&memory),
            Arc::new(open_test_state(temp.path().join("runtime"))),
        );

        let MemoryResponse::Remembered { evidence_id, claim_id, claim_revision, .. } = op(
            &system,
            OperatorMemoryCommand::RememberUserClaim {
                operation_id: OperationId::new(),
                domain: UserClaimDomain::Preference,
                evidence_text: "I prefer jasmine tea".to_string(),
                proposition: "The owner prefers jasmine tea".to_string(),
                observed_at_ms: 1_700_000_000_000,
            },
        ).await else { panic!("expected remembered response") };

        assert!(matches!(
            op(&system, OperatorMemoryCommand::Inspect { record: RecordRef::Claim(claim_id), revision: None }).await,
            MemoryResponse::Inspected { record } if matches!(*record, InspectedRecord::Claim(_))
        ));

        let MemoryResponse::Corrected { correction_evidence_id, replacement_claim_id, replacement_claim_revision, .. } = op(
            &system,
            OperatorMemoryCommand::CorrectUserClaim {
                operation_id: OperationId::new(),
                claim_id,
                expected_revision: claim_revision,
                evidence_text: "Correction: I prefer oolong tea".to_string(),
                replacement_proposition: "The owner prefers oolong tea".to_string(),
                observed_at_ms: 1_700_000_000_100,
            },
        ).await else { panic!("expected corrected response") };
        assert_ne!(correction_evidence_id, evidence_id);
        assert_ne!(replacement_claim_id, claim_id);

        let command = OperatorMemoryCommand::Retract {
            record: RecordRef::Claim(replacement_claim_id),
            expected_revision: replacement_claim_revision,
        };
        assert!(matches!(op(&system, command.clone()).await, MemoryResponse::Retraction { revision: 2, .. }));
        assert!(matches!(op(&system, command).await, MemoryResponse::Retraction { revision: 2, .. }));
    }

    #[tokio::test]
    async fn operator_adjudication_feedback_and_artifact_commands_use_native_authority() {
        use mmdb::native_memory::{
            EvidenceRevisionPin, NewProposalBundle, NewProposalReview, ProposalChange,
            ProposalDraftId, ProposalReviewVerdict, ProposalSourceJobId,
        };

        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create_context(temp.path().join("memory")).unwrap());
        let evidence = memory
            .capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(1_700_000_000_000),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "I prefer hand-picked oolong".to_string(),
                },
            )
            .unwrap();
        let recalled = memory
            .recall(RecallQuery { text: "hand-picked oolong".into(), scopes: vec![Scope::Personal], valid_at_ms: None, limit: 5 })
            .unwrap();
        let recall_case = memory.inspect_recall_case(recalled.case_id).unwrap().unwrap();
        let proposal = memory
            .submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: vec![EvidenceRevisionPin { id: evidence.id, revision: evidence.availability_revision }],
                    changes: vec![ProposalChange::CreateClaim {
                        draft_id: ProposalDraftId::new(),
                        domain: ClaimDomain::UserPreference,
                        temporal: TemporalFacts::observed_at(1_700_000_000_000),
                        proposition: "The owner prefers hand-picked oolong".to_string(),
                        evidence_ids: vec![evidence.id],
                    }],
                },
            )
            .unwrap();
        let review = memory
            .review_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalReview {
                    proposal_id: proposal.id,
                    proposal_revision: proposal.revision,
                    recall_case_id: recall_case.id,
                    recall_case_revision: recall_case.revision,
                    verdict: ProposalReviewVerdict::Approve,
                    findings: vec![],
                },
            )
            .unwrap();
        let system = AssistantMemory::new(Arc::clone(&memory), Arc::new(open_test_state(temp.path().join("runtime"))));

        assert!(matches!(
            op(&system, OperatorMemoryCommand::ListProposals { queue: ProposalQueue::AwaitingAdjudication, limit: 10 }).await,
            MemoryResponse::Proposals { entries, .. } if entries.len() == 1 && entries[0].latest_review.is_some()
        ));
        assert!(matches!(
            op(&system, OperatorMemoryCommand::AdjudicateProposal {
                operation_id: OperationId::new(),
                proposal_id: proposal.id,
                expected_proposal_revision: review.proposal.revision,
                review_case_id: review.review_case_id,
                expected_review_revision: review.review_revision,
                decision: ProposalDecision::Accept,
            }).await,
            MemoryResponse::ProposalAdjudicated { receipt }
                if receipt.proposal.status == mmdb::native_memory::ProposalStatus::Applied && receipt.draft_mappings.len() == 1
        ));

        let candidate = recall_case.candidates.first().unwrap();
        assert!(matches!(
            op(&system, OperatorMemoryCommand::RecordRecallFeedback {
                operation_id: OperationId::new(),
                recall_case_id: recall_case.id,
                recall_case_revision: recall_case.revision,
                candidate: Some(RecordRevisionPin { record: candidate.record, revision: candidate.revision }),
                kind: RecallFeedbackKind::Relevant,
            }).await,
            MemoryResponse::RecallFeedbackRecorded { feedback } if feedback.kind == RecallFeedbackKind::Relevant
        ));

        let MemoryResponse::ArtifactCollectionCreated { receipt: collection } = op(
            &system,
            OperatorMemoryCommand::CreateArtifactCollection { operation_id: OperationId::new(), label: "Tea handbook".to_string() },
        ).await else { panic!("expected collection receipt") };
        let MemoryResponse::ArtifactSnapshotImported { receipt: snapshot } = op(
            &system,
            OperatorMemoryCommand::ImportArtifactSnapshot {
                operation_id: OperationId::new(),
                collection_id: collection.id,
                expected_collection_revision: collection.availability_revision,
                observed_at_ms: 1_700_000_000_000,
                media_type: "text/plain".to_string(),
                bytes: b"oolong origin notes".to_vec(),
            },
        ).await else { panic!("expected snapshot receipt") };
        assert!(matches!(
            op(&system, OperatorMemoryCommand::CreateArtifactPassages {
                operation_id: OperationId::new(),
                snapshot_id: snapshot.id,
                expected_snapshot_revision: snapshot.availability_revision,
                passages: vec![NewArtifactPassage {
                    locator: mmdb::native_memory::ArtifactLocator {
                        ordinal: 0,
                        byte_range: Some(mmdb::native_memory::ArtifactRange { start: 0, end_exclusive: 6 }),
                        page_range: None,
                        time_range_ms: None,
                    },
                    text: "oolong".to_string(),
                }],
            }).await,
            MemoryResponse::ArtifactPassagesCreated { receipt } if receipt.passages.len() == 1
        ));
        assert!(matches!(
            op(&system, OperatorMemoryCommand::MaterializeArtifactSnapshot { snapshot_id: snapshot.id }).await,
            MemoryResponse::ArtifactSnapshotMaterialized { blob: Some(blob) } if blob.bytes == b"oolong origin notes"
        ));
    }

    #[test]
    fn daemon_operator_wire_uses_base64_for_binary_payloads() {
        let command = OperatorMemoryCommand::ImportArtifactSnapshot {
            operation_id: OperationId::new(),
            collection_id: ArtifactCollectionId::new(),
            expected_collection_revision: 1,
            observed_at_ms: 1,
            media_type: "application/octet-stream".to_string(),
            bytes: vec![0, 1, 2, 255],
        };
        let encoded = serde_json::to_value(&command).unwrap();
        assert_eq!(encoded["command"], "import_artifact_snapshot");
        assert!(encoded["bytes"].is_string());
        assert!(matches!(
            serde_json::from_value::<OperatorMemoryCommand>(encoded).unwrap(),
            OperatorMemoryCommand::ImportArtifactSnapshot { bytes, .. } if bytes == vec![0, 1, 2, 255]
        ));

        let response = MemoryResponse::EvidenceSourceResolved {
            pin: CanonicalRuntimeSourcePin {
                session_id: "session-1".to_string(),
                run_id: "run-1".to_string(),
                observed_state_revision: 1,
                source: CanonicalRuntimeSourceKind::ToolCall {
                    tool_call_id: "tool-1".to_string(),
                },
                content_digest: [7; 32],
                byte_len: 4,
            },
            bytes: vec![0, 1, 2, 255],
        };
        let encoded = serde_json::to_value(&response).unwrap();
        assert!(encoded["bytes"].is_string());
        assert!(matches!(
            serde_json::from_value::<MemoryResponse>(encoded).unwrap(),
            MemoryResponse::EvidenceSourceResolved { bytes, .. } if bytes == vec![0, 1, 2, 255]
        ));
    }
}
