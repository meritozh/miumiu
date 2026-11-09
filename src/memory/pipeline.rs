//! Durable Dream/Lawyer projection from terminal turn evidence.

use std::collections::BTreeMap;
use std::sync::Arc;

use mmdb::native_memory::EvidenceClass;
use mmdb::native_memory::{
    Actor, ClaimDomain, EntityKind, EvidenceId, EvidenceLifecycle, EvidenceLifecycleTruth,
    EvidenceRevisionPin, InspectedRecord, MemoryDatabase, NewEvidence, NewProposalBundle,
    NewProposalReview, OperationContext, OperationId, ProposalChange, ProposalDraftId,
    ProposalEndpoint, ProposalId, ProposalReceipt, ProposalReviewFinding, ProposalReviewReceipt,
    ProposalReviewVerdict, ProposalSourceJobId, RecallCaseId, RecordRef, RecordRevisionPin,
    RelationKind, ReviewFindingCode, RevisionSelector, Scope, TemporalFacts, TerminalTurnStatus,
};
use serde::{Deserialize, Serialize};
use ulid::Ulid;

use crate::memory::inference::{
    CandidateKind, CandidateToken, DraftToken, DreamCandidate, DreamCandidateRelation, DreamChange,
    DreamClaimDomain, DreamEndpoint, DreamEntityKind, DreamEvidence, DreamEvidenceLifecycle,
    DreamExistingEndpoint, DreamInput, DreamOutput, DreamRecordState, DreamRelationKind,
    DreamTemporalFacts, EvidenceToken, LawyerFindingCode, LawyerInput, LawyerOutput, LawyerPin,
    LawyerVerdict, MemoryInference, RelatedEndpointToken, MAX_INFERENCE_CANDIDATES,
    MAX_INFERENCE_EVIDENCE,
};
use crate::memory::system::{
    bounded_native_source_text, pin_conversation_evidence_source, pin_tool_evidence_source,
    MemoryScopeGates, TerminalTurnOutcome,
};
use crate::runtime::conversation::{ConversationItemContent, ConversationStatus};
use crate::runtime::graph::model::EffectClass;
use crate::runtime::store::{RuntimeStore, ToolCallEntry};
use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

// Keeping each projection view small makes the aggregate Dream request stay
// below its global bound even when both evidence and candidate pools are full.
// Native evidence remains exact and is never truncated by this adapter.
const MAX_PIPELINE_MODEL_TEXT_BYTES: usize = 1_024;

pub(crate) fn classify_tool_evidence(
    effect: ToolEffectContract,
    outcome: ToolOutcome,
) -> EvidenceClass {
    match outcome {
        ToolOutcome::RejectedBeforeDispatch | ToolOutcome::FailedNoEffect => {
            EvidenceClass::ToolObservation
        }
        ToolOutcome::Succeeded | ToolOutcome::EffectUnknown => match effect.effect_class {
            EffectClass::Pure | EffectClass::ReadOnly => EvidenceClass::ToolObservation,
            EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite => {
                EvidenceClass::ActionOutcome
            }
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PipelineStage {
    PendingSources,
    CapturingSources,
    SourcesCaptured,
    ProposalSubmitted,
    ReviewPrepared,
    Reviewed,
    NoChanges,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct DurablePipelineState {
    source_job_id: ProposalSourceJobId,
    stage: PipelineStage,
    source_evidence: Vec<EvidenceRevisionPin>,
    proposal: Option<ProposalReceipt>,
    prepared_review: Option<NewProposalReview>,
    review: Option<ProposalReviewReceipt>,
}

/// Scheduler-owned jobs persist this envelope without knowing the pipeline's
/// internal state shape. The pipeline schema can therefore advance without
/// changing the surrounding outbox envelope, and decoding happens only when
/// a validated job is ready to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct DurablePipelineCheckpoint {
    schema_version: u32,
    payload: serde_json::Value,
}

impl DurablePipelineCheckpoint {
    const SCHEMA_VERSION: u32 = 1;

    pub(crate) fn new(source_job_id: ProposalSourceJobId) -> Self {
        Self::encode(&DurablePipelineState::new(source_job_id))
            .expect("pipeline state has an infallible JSON representation")
    }

    pub(crate) fn encode(state: &DurablePipelineState) -> anyhow::Result<Self> {
        Ok(Self {
            schema_version: Self::SCHEMA_VERSION,
            payload: serde_json::to_value(state)?,
        })
    }

    pub(crate) fn decode(&self) -> anyhow::Result<DurablePipelineState> {
        anyhow::ensure!(
            self.schema_version == Self::SCHEMA_VERSION,
            "unsupported durable pipeline checkpoint schema"
        );
        Ok(serde_json::from_value(self.payload.clone())?)
    }
}

impl DurablePipelineState {
    pub(crate) fn new(source_job_id: ProposalSourceJobId) -> Self {
        Self {
            source_job_id,
            stage: PipelineStage::PendingSources,
            source_evidence: Vec::new(),
            proposal: None,
            prepared_review: None,
            review: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_complete(&self) -> bool {
        matches!(
            self.stage,
            PipelineStage::Reviewed | PipelineStage::NoChanges
        )
    }

    #[cfg(test)]
    pub(crate) fn stage(&self) -> PipelineStage {
        self.stage
    }

    #[cfg(test)]
    fn follows_native_mutation(&self) -> bool {
        matches!(
            self.stage,
            PipelineStage::ProposalSubmitted | PipelineStage::Reviewed
        ) || (self.stage == PipelineStage::CapturingSources && self.source_evidence.len() > 1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PipelineJob {
    session_id: String,
    run_id: String,
    source_job_id: ProposalSourceJobId,
    user_evidence_id: EvidenceId,
    recall_case_id: RecallCaseId,
    terminal_outcome: TerminalTurnOutcome,
    tool_outcome_ids: Vec<String>,
}

impl PipelineJob {
    pub(crate) fn terminal(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        user_evidence_id: EvidenceId,
        recall_case_id: RecallCaseId,
        terminal_outcome: TerminalTurnOutcome,
        mut tool_outcome_ids: Vec<String>,
    ) -> Self {
        let run_id = run_id.into();
        tool_outcome_ids.sort();
        tool_outcome_ids.dedup();
        Self {
            session_id: session_id.into(),
            source_job_id: source_job_id_for_run(&run_id),
            run_id,
            user_evidence_id,
            recall_case_id,
            terminal_outcome,
            tool_outcome_ids,
        }
    }

    #[cfg(test)]
    pub(crate) fn source_job_id(&self) -> ProposalSourceJobId {
        self.source_job_id
    }
}

pub(crate) fn source_job_id_for_run(run_id: &str) -> ProposalSourceJobId {
    ProposalSourceJobId(deterministic_ulid(
        b"miumiu.memory.pipeline.source-job.v1\0",
        &[run_id.as_bytes()],
    ))
}

pub(crate) fn draft_id_for_source_job(
    source_job_id: ProposalSourceJobId,
    index: usize,
) -> ProposalDraftId {
    let token = DraftToken::for_index(index);
    ProposalDraftId(deterministic_ulid(
        b"miumiu.memory.pipeline.draft.v1\0",
        &[
            source_job_id.to_string().as_bytes(),
            token.as_str().as_bytes(),
        ],
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipelineResult {
    Reviewed,
    NoChanges,
}

pub(crate) struct MemoryPipelineWorker {
    memory: Arc<MemoryDatabase>,
    runtime: Arc<RuntimeStore>,
    inference: Arc<dyn MemoryInference>,
    scoped_gates: Arc<MemoryScopeGates>,
}

impl MemoryPipelineWorker {
    #[cfg(test)]
    pub(crate) fn new(
        memory: Arc<MemoryDatabase>,
        runtime: Arc<RuntimeStore>,
        inference: Arc<dyn MemoryInference>,
    ) -> Self {
        Self::with_gates(
            memory,
            runtime,
            inference,
            Arc::new(MemoryScopeGates::default()),
        )
    }

    pub(crate) fn with_gates(
        memory: Arc<MemoryDatabase>,
        runtime: Arc<RuntimeStore>,
        inference: Arc<dyn MemoryInference>,
        scoped_gates: Arc<MemoryScopeGates>,
    ) -> Self {
        Self {
            memory,
            runtime,
            inference,
            scoped_gates,
        }
    }

    pub(crate) async fn process<F>(
        &self,
        job: &PipelineJob,
        state: &mut DurablePipelineState,
        mut checkpoint: F,
    ) -> anyhow::Result<PipelineResult>
    where
        F: FnMut(&DurablePipelineState) -> anyhow::Result<()>,
    {
        anyhow::ensure!(
            state.source_job_id == job.source_job_id,
            "pipeline state belongs to a different source job"
        );
        if state.stage == PipelineStage::Reviewed {
            return Ok(PipelineResult::Reviewed);
        }
        if state.stage == PipelineStage::NoChanges {
            return Ok(PipelineResult::NoChanges);
        }

        let user_evidence = self
            .memory
            .inspect_evidence(job.user_evidence_id)?
            .ok_or_else(|| anyhow::anyhow!("terminal user evidence is unavailable"))?;
        anyhow::ensure!(
            user_evidence.availability.state == mmdb::native_memory::RecordState::Active,
            "terminal user evidence is not active"
        );
        anyhow::ensure!(
            user_evidence.header.scope == Scope::Personal,
            "Phase 2 supports personal memory scope only"
        );
        let user_pin = EvidenceRevisionPin {
            id: job.user_evidence_id,
            revision: user_evidence.availability.revision,
        };

        if state.stage == PipelineStage::PendingSources {
            let mut next = state.clone();
            next.stage = PipelineStage::CapturingSources;
            next.source_evidence = vec![user_pin];
            persist_checkpoint(state, next, &mut checkpoint)?;
        }
        anyhow::ensure!(
            state.source_evidence.first() == Some(&user_pin),
            "pipeline source evidence does not begin with the terminal user evidence"
        );

        if state.stage == PipelineStage::CapturingSources {
            let planned = self
                .terminal_evidence(job, user_evidence.header.temporal.observed_at_ms)
                .await?;
            let captured_count = state.source_evidence.len().saturating_sub(1);
            anyhow::ensure!(
                captured_count <= planned.len(),
                "pipeline captured more terminal evidence than its canonical source plan"
            );
            for source in planned.into_iter().skip(captured_count) {
                let operation = OperationContext {
                    id: deterministic_operation_id(
                        b"miumiu.memory.pipeline.capture.v1\0",
                        job.source_job_id,
                        source.key.as_bytes(),
                    ),
                    actor: Actor::System,
                };
                let receipt = self.memory.capture_evidence(
                    operation,
                    NewEvidence {
                        class: source.class,
                        scope: Scope::Personal,
                        temporal: TemporalFacts::observed_at(source.observed_at_ms),
                        lifecycle: EvidenceLifecycle::TerminalTurn {
                            source_event_id: source_event_id(job.source_job_id, &source.key),
                            status: source.lifecycle_status,
                        },
                        text: source.text,
                    },
                )?;
                let _evidence_guard = self.scoped_gates.lock_evidence(receipt.id).await;
                let captured = self
                    .memory
                    .inspect_evidence(receipt.id)?
                    .ok_or_else(|| anyhow::anyhow!("captured terminal evidence is unavailable"))?;
                anyhow::ensure!(
                    captured.availability.state == mmdb::native_memory::RecordState::Active
                        && captured.text.is_some(),
                    "captured terminal evidence became unavailable before source pinning"
                );
                source
                    .origin
                    .pin(&self.runtime, receipt.id, &job.session_id, &job.run_id)?;
                let mut next = state.clone();
                next.source_evidence.push(EvidenceRevisionPin {
                    id: receipt.id,
                    revision: receipt.availability_revision,
                });
                persist_checkpoint(state, next, &mut checkpoint)?;
            }
            let mut next = state.clone();
            next.stage = PipelineStage::SourcesCaptured;
            persist_checkpoint(state, next, &mut checkpoint)?;
        }

        let tokenized = self.tokenized_input(job, state).await?;

        if state.stage == PipelineStage::SourcesCaptured {
            // The durable source-job index is authoritative across a crash
            // after native proposal submission but before the runtime-state
            // checkpoint. Check it before invoking Dream again.
            if let Some(existing) = self.memory.proposal_by_source_job(job.source_job_id)? {
                let mut next = state.clone();
                next.stage = PipelineStage::ProposalSubmitted;
                next.proposal = Some(proposal_receipt(&existing.header));
                persist_checkpoint(state, next, &mut checkpoint)?;
            } else {
                let provider_input = tokenized.input.provider_safe_projection();
                let output = self.inference.dream(&provider_input).await?;
                output.validate_for(&provider_input)?;
                output.validate_provider_safe()?;
                if output.changes.is_empty() {
                    let mut next = state.clone();
                    next.stage = PipelineStage::NoChanges;
                    persist_checkpoint(state, next, &mut checkpoint)?;
                    return Ok(PipelineResult::NoChanges);
                }
                // The runtime outbox must remain content-free because it has a
                // different reset/purge lifecycle from semantic memory. A
                // crash in the narrow interval after Dream returns but before
                // native submission may repeat inference; after submission,
                // `proposal_by_source_job` prevents both another model call
                // and another proposal.
                let bundle = tokenized.to_native_bundle(job.source_job_id, &output)?;
                let receipt = self.memory.submit_proposal(
                    OperationContext {
                        id: deterministic_operation_id(
                            b"miumiu.memory.pipeline.proposal.v1\0",
                            job.source_job_id,
                            b"proposal",
                        ),
                        actor: Actor::Assistant,
                    },
                    bundle,
                )?;
                let mut next = state.clone();
                next.stage = PipelineStage::ProposalSubmitted;
                next.proposal = Some(receipt);
                persist_checkpoint(state, next, &mut checkpoint)?;
            }
        }

        if state.stage == PipelineStage::ProposalSubmitted {
            let receipt = state
                .proposal
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("submitted pipeline proposal has no receipt"))?;
            let proposal = self
                .memory
                .inspect_proposal(receipt.id)?
                .ok_or_else(|| anyhow::anyhow!("submitted pipeline proposal is unavailable"))?;
            anyhow::ensure!(
                proposal.header.revision == receipt.revision
                    && proposal.header.status == mmdb::native_memory::ProposalStatus::PendingReview,
                "pipeline proposal is no longer pending at its pinned revision"
            );
            let dream_output = tokenized.dream_output_for_native_proposal(&proposal)?;
            let lawyer_input =
                LawyerInput::new(tokenized.input.provider_safe_projection(), dream_output)?;
            let lawyer_output = self.inference.lawyer(&lawyer_input).await?;
            lawyer_output.validate_for(&lawyer_input)?;
            let recall_case = self
                .memory
                .inspect_recall_case(job.recall_case_id)?
                .ok_or_else(|| anyhow::anyhow!("pipeline recall case is unavailable"))?;
            let review = tokenized.to_native_review(
                receipt.id,
                receipt.revision,
                job.recall_case_id,
                recall_case.revision,
                &lawyer_output,
            )?;
            let mut next = state.clone();
            next.stage = PipelineStage::ReviewPrepared;
            next.prepared_review = Some(review);
            persist_checkpoint(state, next, &mut checkpoint)?;
        }

        if state.stage == PipelineStage::ReviewPrepared {
            let prepared = state
                .prepared_review
                .clone()
                .ok_or_else(|| anyhow::anyhow!("prepared pipeline review is missing"))?;
            let receipt = self.memory.review_proposal(
                OperationContext {
                    id: deterministic_operation_id(
                        b"miumiu.memory.pipeline.review.v1\0",
                        job.source_job_id,
                        b"review",
                    ),
                    actor: Actor::Assistant,
                },
                prepared,
            )?;
            let mut next = state.clone();
            next.stage = PipelineStage::Reviewed;
            next.review = Some(receipt);
            persist_checkpoint(state, next, &mut checkpoint)?;
        }

        anyhow::ensure!(
            state.stage == PipelineStage::Reviewed,
            "pipeline stopped before its review became durable"
        );
        Ok(PipelineResult::Reviewed)
    }

    async fn terminal_evidence(
        &self,
        job: &PipelineJob,
        fallback_observed_at_ms: i64,
    ) -> anyhow::Result<Vec<PlannedEvidence>> {
        let lifecycle_status = terminal_lifecycle_status(&job.terminal_outcome);
        let terminal_status = terminal_status_label(&job.terminal_outcome);
        let mut planned = Vec::new();
        for tool_call_id in &job.tool_outcome_ids {
            let tool = self
                .runtime
                .get_tool_call(tool_call_id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("terminal tool receipt `{tool_call_id}` is missing")
                })?;
            anyhow::ensure!(
                tool.session_id == job.session_id && tool.turn_id == job.run_id,
                "terminal tool receipt belongs to a different turn"
            );
            let outcome = tool
                .outcome
                .ok_or_else(|| anyhow::anyhow!("tool receipt `{tool_call_id}` is not terminal"))?;
            let text = canonical_tool_evidence_text(&tool, terminal_status)?;
            planned.push(PlannedEvidence {
                key: format!("tool:{tool_call_id}"),
                origin: PlannedEvidenceOrigin::ToolCall {
                    tool_call_id: tool_call_id.clone(),
                },
                class: classify_tool_evidence(tool.effect_contract, outcome),
                observed_at_ms: epoch_millis_u64_to_i64(
                    tool.completed_at_ts.unwrap_or(tool.started_at_ts),
                ),
                lifecycle_status,
                text,
            });
        }

        if let TerminalTurnOutcome::Completed {
            committed_assistant_message_id: Some(item_id),
        } = &job.terminal_outcome
        {
            let turn = self
                .runtime
                .get_conversation_turn(&job.session_id, &job.run_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("terminal conversation is missing"))?;
            anyhow::ensure!(
                turn.status == ConversationStatus::Completed,
                "assistant commitment requires a completed terminal turn"
            );
            let item = turn
                .items
                .iter()
                .find(|item| item.item_id == *item_id)
                .ok_or_else(|| anyhow::anyhow!("committed assistant message is missing"))?;
            let ConversationItemContent::AssistantMessage { text } = &item.content else {
                anyhow::bail!("committed assistant item is not an assistant message")
            };
            planned.push(PlannedEvidence {
                key: format!("assistant:{item_id}"),
                origin: PlannedEvidenceOrigin::ConversationItem {
                    item_id: item_id.clone(),
                },
                class: EvidenceClass::AssistantCommitment,
                observed_at_ms: item
                    .completed_at_ts
                    .map(epoch_millis_u64_to_i64)
                    .unwrap_or(fallback_observed_at_ms),
                lifecycle_status: TerminalTurnStatus::Completed,
                text: bounded_native_source_text(text),
            });
        }
        Ok(planned)
    }

    async fn tokenized_input(
        &self,
        job: &PipelineJob,
        state: &DurablePipelineState,
    ) -> anyhow::Result<TokenizedInput> {
        anyhow::ensure!(
            matches!(
                state.stage,
                PipelineStage::SourcesCaptured
                    | PipelineStage::ProposalSubmitted
                    | PipelineStage::ReviewPrepared
                    | PipelineStage::Reviewed
                    | PipelineStage::NoChanges
            ),
            "pipeline sources are not complete"
        );
        // The first pin is always the user evidence. A committed assistant
        // message, when present, is the final captured source. Reserve both
        // semantic endpoints before filling the remaining bounded view with a
        // deterministic tool prefix. Every terminal source was already
        // captured in native memory; omitted sources simply cannot be cited by
        // this proposal.
        let mut seen = std::collections::BTreeSet::new();
        let assistant_pin = matches!(
            &job.terminal_outcome,
            TerminalTurnOutcome::Completed {
                committed_assistant_message_id: Some(_)
            }
        )
        .then(|| state.source_evidence.last().copied())
        .flatten();
        let mut source_pins = Vec::with_capacity(MAX_INFERENCE_EVIDENCE);
        if let Some(user_pin) = state.source_evidence.first().copied() {
            seen.insert(user_pin);
            source_pins.push(user_pin);
        }
        let reserved_assistant_slots =
            usize::from(assistant_pin.is_some_and(|pin| !seen.contains(&pin)));
        for pin in state.source_evidence.iter().skip(1).copied() {
            if Some(pin) == assistant_pin || !seen.insert(pin) {
                continue;
            }
            if source_pins.len() >= MAX_INFERENCE_EVIDENCE - reserved_assistant_slots {
                break;
            }
            source_pins.push(pin);
        }
        if let Some(pin) = assistant_pin {
            if seen.insert(pin) && source_pins.len() < MAX_INFERENCE_EVIDENCE {
                source_pins.push(pin);
            }
        }
        anyhow::ensure!(
            source_pins.first() == state.source_evidence.first(),
            "pipeline model view dropped the terminal user evidence"
        );
        let mut evidence = Vec::with_capacity(source_pins.len());
        let mut evidence_pins = BTreeMap::new();
        let mut observed_at_ms = i64::MAX;
        for (index, pin) in source_pins.iter().copied().enumerate() {
            let record = self
                .memory
                .inspect_evidence(pin.id)?
                .ok_or_else(|| anyhow::anyhow!("pipeline source evidence is unavailable"))?;
            anyhow::ensure!(
                record.availability.revision == pin.revision
                    && record.availability.state == mmdb::native_memory::RecordState::Active,
                "pipeline source evidence pin is stale"
            );
            let exact_text = record.text.ok_or_else(|| {
                anyhow::anyhow!("pipeline source evidence payload is unavailable")
            })?;
            observed_at_ms = observed_at_ms.min(record.header.temporal.observed_at_ms);
            let token = EvidenceToken::for_index(index);
            evidence_pins.insert(token.clone(), pin);
            evidence.push(DreamEvidence {
                token,
                class: record.header.class,
                temporal: record.header.temporal.into(),
                lifecycle: dream_evidence_lifecycle(record.header.lifecycle),
                text: evidence_model_view(record.header.class, &exact_text),
            });
        }

        let recall_case = self
            .memory
            .inspect_recall_case(job.recall_case_id)?
            .ok_or_else(|| anyhow::anyhow!("pipeline recall case is unavailable"))?;
        let mut inspected_candidates = Vec::new();
        for candidate in recall_case
            .candidates
            .into_iter()
            .take(MAX_INFERENCE_CANDIDATES)
        {
            let Some(record) = self.memory.inspect(
                candidate.record,
                RevisionSelector::Exact(candidate.revision),
            )?
            else {
                continue;
            };
            if !candidate_is_visible(&record)
                || inspected_candidates
                    .iter()
                    .any(|(record_ref, _, _)| *record_ref == candidate.record)
            {
                continue;
            }
            inspected_candidates.push((candidate.record, candidate.revision, record));
        }
        let candidate_tokens = inspected_candidates
            .iter()
            .enumerate()
            .map(|(index, (record, _, _))| (*record, CandidateToken::for_index(index)))
            .collect::<BTreeMap<_, _>>();
        let mut external_endpoint_tokens = BTreeMap::new();
        let mut candidates = Vec::with_capacity(inspected_candidates.len());
        let mut candidate_pins = BTreeMap::new();
        for (record_ref, revision, record) in inspected_candidates {
            let token = candidate_tokens
                .get(&record_ref)
                .cloned()
                .expect("visible candidate token was assigned");
            candidate_pins.insert(
                token.clone(),
                RecordRevisionPin {
                    record: record_ref,
                    revision,
                },
            );
            let projection =
                candidate_projection(record, &candidate_tokens, &mut external_endpoint_tokens)
                    .expect("visible candidate has a projection");
            candidates.push(DreamCandidate {
                token,
                kind: projection.kind,
                temporal: projection.temporal,
                state: projection.state,
                evidence_class: projection.evidence_class,
                lifecycle: projection.lifecycle,
                relation: projection.relation,
                text: projection.text,
            });
        }
        let input = DreamInput::new(Scope::Personal, observed_at_ms, evidence, candidates)?;
        let draft_ids = input
            .draft_tokens
            .iter()
            .cloned()
            .enumerate()
            .map(|(index, token)| (token, draft_id_for_source_job(job.source_job_id, index)))
            .collect();
        Ok(TokenizedInput {
            input,
            evidence_pins,
            candidate_pins,
            draft_ids,
        })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CanonicalToolEvidence<'a> {
    schema_version: u32,
    terminal_status: &'a str,
    tool: &'a ToolCallEntry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StoredCanonicalToolEvidence {
    schema_version: u32,
    terminal_status: String,
    tool: ToolCallEntry,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OversizedCanonicalToolEvidence {
    schema_version: u32,
    terminal_status: String,
    tool_name: String,
    effect_class: EffectClass,
    outcome: Option<ToolOutcome>,
    status: String,
    started_at_ts: u64,
    completed_at_ts: Option<u64>,
    supports_idempotency_key: bool,
    memory_exposure: MemoryExposureContract,
    exposed: ToolMemoryExposureView,
    payload_values_withheld: bool,
    original_bytes: usize,
    payload_digest: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolInferenceView<'a> {
    schema_version: u32,
    terminal_status: &'a str,
    tool_name: &'a str,
    effect_class: EffectClass,
    outcome: Option<ToolOutcome>,
    status: &'a str,
    started_at_ts: u64,
    completed_at_ts: Option<u64>,
    supports_idempotency_key: bool,
    exposed: ToolMemoryExposureView,
    payload_values_withheld: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ToolMemoryExposureView {
    schema_version: u32,
    contract_valid: bool,
    arguments: BTreeMap<String, serde_json::Value>,
    result: BTreeMap<String, serde_json::Value>,
    error: BTreeMap<String, serde_json::Value>,
    redacted_fields: usize,
    missing_fields: usize,
    aggregate_bytes: usize,
    truncated: bool,
}

struct PlannedEvidence {
    key: String,
    origin: PlannedEvidenceOrigin,
    class: EvidenceClass,
    observed_at_ms: i64,
    lifecycle_status: TerminalTurnStatus,
    text: String,
}

enum PlannedEvidenceOrigin {
    ToolCall { tool_call_id: String },
    ConversationItem { item_id: String },
}

impl PlannedEvidenceOrigin {
    fn pin(
        &self,
        runtime: &RuntimeStore,
        evidence_id: EvidenceId,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<()> {
        match self {
            Self::ToolCall { tool_call_id } => {
                pin_tool_evidence_source(
                    runtime.state(),
                    evidence_id,
                    session_id,
                    run_id,
                    tool_call_id,
                )?;
            }
            Self::ConversationItem { item_id } => {
                pin_conversation_evidence_source(
                    runtime.state(),
                    evidence_id,
                    session_id,
                    run_id,
                    item_id,
                )?;
            }
        }
        Ok(())
    }
}

struct TokenizedInput {
    input: DreamInput,
    evidence_pins: BTreeMap<EvidenceToken, EvidenceRevisionPin>,
    candidate_pins: BTreeMap<CandidateToken, RecordRevisionPin>,
    draft_ids: BTreeMap<DraftToken, ProposalDraftId>,
}

impl TokenizedInput {
    fn to_native_bundle(
        &self,
        source_job_id: ProposalSourceJobId,
        output: &DreamOutput,
    ) -> anyhow::Result<NewProposalBundle> {
        output.validate_provider_safe()?;
        let changes = output
            .changes
            .iter()
            .map(|change| self.to_native_change(change))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut source_evidence = self.evidence_pins.values().copied().collect::<Vec<_>>();
        source_evidence.sort();
        source_evidence.dedup();
        Ok(NewProposalBundle {
            source_job_id,
            scope: self.input.scope.clone(),
            source_evidence,
            changes,
        })
    }

    fn to_native_change(&self, change: &DreamChange) -> anyhow::Result<ProposalChange> {
        let temporal = TemporalFacts::observed_at(self.input.observed_at_ms);
        Ok(match change {
            DreamChange::CreateClaim {
                draft,
                domain,
                proposition,
                evidence,
            } => ProposalChange::CreateClaim {
                draft_id: self.draft_id(draft)?,
                domain: (*domain).into(),
                temporal,
                proposition: proposition.clone(),
                evidence_ids: self.evidence_ids(evidence)?,
            },
            DreamChange::CreateEntity {
                draft,
                kind,
                canonical_name,
                aliases,
                evidence,
            } => ProposalChange::CreateEntity {
                draft_id: self.draft_id(draft)?,
                kind: (*kind).into(),
                temporal,
                canonical_name: canonical_name.clone(),
                aliases: aliases.clone(),
                evidence_ids: self.evidence_ids(evidence)?,
            },
            DreamChange::CreateRelation {
                draft,
                from,
                to,
                kind,
                evidence,
                qualifier,
            } => ProposalChange::CreateRelation {
                draft_id: self.draft_id(draft)?,
                from: self.endpoint(from)?,
                to: self.endpoint(to)?,
                kind: (*kind).into(),
                evidence_ids: self.evidence_ids(evidence)?,
                qualifier: qualifier.clone(),
            },
            DreamChange::Retract { target } => ProposalChange::Retract {
                target: self.candidate_pin(target)?,
            },
            DreamChange::Supersede {
                target,
                replacement,
            } => ProposalChange::Supersede {
                target: self.candidate_pin(target)?,
                replacement: self.draft_id(replacement)?,
            },
        })
    }

    fn dream_output_for_native_proposal(
        &self,
        proposal: &mmdb::native_memory::ProposalRecord,
    ) -> anyhow::Result<DreamOutput> {
        let changes = proposal
            .changes
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("pipeline proposal payload is unavailable"))?
            .iter()
            .map(|change| self.dream_change_for_native(change))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let output = DreamOutput { changes };
        output.validate_for(&self.input)?;
        Ok(output)
    }

    fn dream_change_for_native(&self, change: &ProposalChange) -> anyhow::Result<DreamChange> {
        Ok(match change {
            ProposalChange::CreateClaim {
                draft_id,
                domain,
                proposition,
                evidence_ids,
                ..
            } => DreamChange::CreateClaim {
                draft: self.draft_token(*draft_id)?,
                domain: dream_claim_domain(*domain),
                proposition: proposition.clone(),
                evidence: self.evidence_tokens(evidence_ids)?,
            },
            ProposalChange::CreateEntity {
                draft_id,
                kind,
                canonical_name,
                aliases,
                evidence_ids,
                ..
            } => DreamChange::CreateEntity {
                draft: self.draft_token(*draft_id)?,
                kind: dream_entity_kind(*kind),
                canonical_name: canonical_name.clone(),
                aliases: aliases.clone(),
                evidence: self.evidence_tokens(evidence_ids)?,
            },
            ProposalChange::CreateRelation {
                draft_id,
                from,
                to,
                kind,
                evidence_ids,
                qualifier,
            } => DreamChange::CreateRelation {
                draft: self.draft_token(*draft_id)?,
                from: self.dream_endpoint(*from)?,
                to: self.dream_endpoint(*to)?,
                kind: dream_relation_kind(*kind),
                evidence: self.evidence_tokens(evidence_ids)?,
                qualifier: qualifier.clone(),
            },
            ProposalChange::Retract { target } => DreamChange::Retract {
                target: self.candidate_token(*target)?,
            },
            ProposalChange::Supersede {
                target,
                replacement,
            } => DreamChange::Supersede {
                target: self.candidate_token(*target)?,
                replacement: self.draft_token(*replacement)?,
            },
        })
    }

    fn to_native_review(
        &self,
        proposal_id: ProposalId,
        proposal_revision: u64,
        recall_case_id: RecallCaseId,
        recall_case_revision: u64,
        output: &LawyerOutput,
    ) -> anyhow::Result<NewProposalReview> {
        Ok(NewProposalReview {
            proposal_id,
            proposal_revision,
            recall_case_id,
            recall_case_revision,
            verdict: match output.verdict {
                LawyerVerdict::Approve => ProposalReviewVerdict::Approve,
                LawyerVerdict::Reject => ProposalReviewVerdict::Reject,
                LawyerVerdict::NeedsUser => ProposalReviewVerdict::NeedsUser,
                LawyerVerdict::Unsupported => ProposalReviewVerdict::Unsupported,
            },
            findings: output
                .findings
                .iter()
                .map(|finding| {
                    Ok(ProposalReviewFinding {
                        code: review_finding_code(finding.code),
                        change_index: finding.change_index,
                        pins: finding
                            .pins
                            .iter()
                            .map(|pin| self.review_pin(pin))
                            .collect::<anyhow::Result<Vec<_>>>()?,
                    })
                })
                .collect::<anyhow::Result<Vec<_>>>()?,
        })
    }

    fn endpoint(&self, endpoint: &DreamEndpoint) -> anyhow::Result<ProposalEndpoint> {
        Ok(match endpoint {
            DreamEndpoint::Draft { token } => ProposalEndpoint::Draft(self.draft_id(token)?),
            DreamEndpoint::Candidate { token } => {
                ProposalEndpoint::Existing(self.candidate_pin(token)?)
            }
        })
    }

    fn dream_endpoint(&self, endpoint: ProposalEndpoint) -> anyhow::Result<DreamEndpoint> {
        Ok(match endpoint {
            ProposalEndpoint::Draft(id) => DreamEndpoint::Draft {
                token: self.draft_token(id)?,
            },
            ProposalEndpoint::Existing(pin) => DreamEndpoint::Candidate {
                token: self.candidate_token(pin)?,
            },
        })
    }

    fn review_pin(&self, pin: &LawyerPin) -> anyhow::Result<RecordRevisionPin> {
        match pin {
            LawyerPin::Evidence { token } => self
                .evidence_pins
                .get(token)
                .copied()
                .map(|pin| RecordRevisionPin {
                    record: RecordRef::Evidence(pin.id),
                    revision: pin.revision,
                })
                .ok_or_else(|| anyhow::anyhow!("Lawyer used an unknown evidence token")),
            LawyerPin::Candidate { token } => self.candidate_pin(token),
        }
    }

    fn evidence_ids(&self, tokens: &[EvidenceToken]) -> anyhow::Result<Vec<EvidenceId>> {
        tokens
            .iter()
            .map(|token| {
                self.evidence_pins
                    .get(token)
                    .map(|pin| pin.id)
                    .ok_or_else(|| anyhow::anyhow!("Dream used an unknown evidence token"))
            })
            .collect()
    }

    fn evidence_tokens(&self, ids: &[EvidenceId]) -> anyhow::Result<Vec<EvidenceToken>> {
        ids.iter()
            .map(|id| {
                self.evidence_pins
                    .iter()
                    .find_map(|(token, pin)| (pin.id == *id).then(|| token.clone()))
                    .ok_or_else(|| anyhow::anyhow!("proposal used an unpinned evidence source"))
            })
            .collect()
    }

    fn candidate_pin(&self, token: &CandidateToken) -> anyhow::Result<RecordRevisionPin> {
        self.candidate_pins
            .get(token)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("Dream used an unknown candidate token"))
    }

    fn candidate_token(&self, pin: RecordRevisionPin) -> anyhow::Result<CandidateToken> {
        self.candidate_pins
            .iter()
            .find_map(|(token, candidate)| (*candidate == pin).then(|| token.clone()))
            .ok_or_else(|| anyhow::anyhow!("proposal used an unpinned candidate"))
    }

    fn draft_id(&self, token: &DraftToken) -> anyhow::Result<ProposalDraftId> {
        self.draft_ids
            .get(token)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("Dream used an unknown draft token"))
    }

    fn draft_token(&self, id: ProposalDraftId) -> anyhow::Result<DraftToken> {
        self.draft_ids
            .iter()
            .find_map(|(token, draft)| (*draft == id).then(|| token.clone()))
            .ok_or_else(|| anyhow::anyhow!("proposal used an unknown draft identifier"))
    }
}

fn persist_checkpoint<F>(
    state: &mut DurablePipelineState,
    next: DurablePipelineState,
    checkpoint: &mut F,
) -> anyhow::Result<()>
where
    F: FnMut(&DurablePipelineState) -> anyhow::Result<()>,
{
    checkpoint(&next)?;
    *state = next;
    Ok(())
}

fn terminal_lifecycle_status(outcome: &TerminalTurnOutcome) -> TerminalTurnStatus {
    match outcome {
        TerminalTurnOutcome::Completed { .. } => TerminalTurnStatus::Completed,
        TerminalTurnOutcome::Failed { .. } => TerminalTurnStatus::Failed,
        TerminalTurnOutcome::Cancelled { .. } => TerminalTurnStatus::Cancelled,
        TerminalTurnOutcome::Interrupted { .. } => TerminalTurnStatus::Interrupted,
    }
}

fn terminal_status_label(outcome: &TerminalTurnOutcome) -> &'static str {
    match outcome {
        TerminalTurnOutcome::Completed { .. } => "completed",
        TerminalTurnOutcome::Failed { .. } => "failed",
        TerminalTurnOutcome::Cancelled { .. } => "cancelled",
        TerminalTurnOutcome::Interrupted { .. } => "interrupted",
    }
}

fn epoch_millis_u64_to_i64(milliseconds: u64) -> i64 {
    milliseconds.min(i64::MAX as u64) as i64
}

fn source_event_id(source_job_id: ProposalSourceJobId, key: &str) -> String {
    let id = deterministic_ulid(
        b"miumiu.memory.pipeline.source-event.v1\0",
        &[source_job_id.to_string().as_bytes(), key.as_bytes()],
    );
    format!("memory-source-{id}")
}

fn deterministic_operation_id(
    domain: &[u8],
    source_job_id: ProposalSourceJobId,
    discriminator: &[u8],
) -> OperationId {
    OperationId(deterministic_ulid(
        domain,
        &[source_job_id.to_string().as_bytes(), discriminator],
    ))
}

fn deterministic_ulid(domain: &[u8], pieces: &[&[u8]]) -> Ulid {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    for piece in pieces {
        hasher.update(&(piece.len() as u64).to_be_bytes());
        hasher.update(piece);
    }
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    Ulid::from(u128::from_be_bytes(bytes))
}

struct CandidateProjection {
    kind: CandidateKind,
    temporal: DreamTemporalFacts,
    state: DreamRecordState,
    evidence_class: Option<EvidenceClass>,
    lifecycle: Option<DreamEvidenceLifecycle>,
    relation: Option<DreamCandidateRelation>,
    text: String,
}

fn candidate_is_visible(record: &InspectedRecord) -> bool {
    match record {
        InspectedRecord::Evidence(record) => record.text.is_some(),
        InspectedRecord::Claim(record) => record.proposition.is_some(),
        InspectedRecord::Entity(record) => record.canonical_name.is_some(),
        InspectedRecord::SemanticRelation(record) => record.payload_available,
        InspectedRecord::Proposal(_)
        | InspectedRecord::ProposalReview(_)
        | InspectedRecord::ArtifactCollection(_)
        | InspectedRecord::ArtifactSnapshot(_)
        | InspectedRecord::ArtifactPassage(_) => false,
    }
}

fn candidate_projection(
    record: InspectedRecord,
    candidate_tokens: &BTreeMap<RecordRef, CandidateToken>,
    external_tokens: &mut BTreeMap<RecordRef, RelatedEndpointToken>,
) -> Option<CandidateProjection> {
    match record {
        InspectedRecord::Evidence(record) => record.text.map(|text| CandidateProjection {
            kind: CandidateKind::Evidence,
            temporal: record.header.temporal.into(),
            state: record.availability.state.into(),
            evidence_class: Some(record.header.class),
            lifecycle: Some(dream_evidence_lifecycle(record.header.lifecycle)),
            relation: None,
            text: evidence_model_view(record.header.class, &text),
        }),
        InspectedRecord::Claim(record) => record.proposition.map(|text| CandidateProjection {
            kind: CandidateKind::Claim,
            temporal: record.header.temporal.into(),
            state: record.header.state.into(),
            evidence_class: None,
            lifecycle: None,
            relation: None,
            text: bounded_model_text(&text),
        }),
        InspectedRecord::Entity(record) => record.canonical_name.map(|name| {
            let text = std::iter::once(name)
                .chain(record.aliases)
                .collect::<Vec<_>>()
                .join("; ");
            CandidateProjection {
                kind: CandidateKind::Entity,
                temporal: record.header.temporal.into(),
                state: record.header.state.into(),
                evidence_class: None,
                lifecycle: None,
                relation: None,
                text: bounded_model_text(&text),
            }
        }),
        InspectedRecord::SemanticRelation(record) if record.payload_available => {
            Some(CandidateProjection {
                kind: CandidateKind::SemanticRelation,
                temporal: TemporalFacts::observed_at(record.header.recorded_at_ms).into(),
                state: record.header.state.into(),
                evidence_class: None,
                lifecycle: None,
                relation: Some(DreamCandidateRelation {
                    from: existing_relation_endpoint(
                        record.header.from,
                        candidate_tokens,
                        external_tokens,
                    ),
                    to: existing_relation_endpoint(
                        record.header.to,
                        candidate_tokens,
                        external_tokens,
                    ),
                    kind: dream_relation_kind(record.header.kind),
                }),
                text: bounded_model_text(
                    &record
                        .qualifier
                        .unwrap_or_else(|| format!("{:?}", record.header.kind)),
                ),
            })
        }
        InspectedRecord::SemanticRelation(_)
        | InspectedRecord::Proposal(_)
        | InspectedRecord::ProposalReview(_)
        | InspectedRecord::ArtifactCollection(_)
        | InspectedRecord::ArtifactSnapshot(_)
        | InspectedRecord::ArtifactPassage(_) => None,
    }
}

fn existing_relation_endpoint(
    record: RecordRef,
    candidate_tokens: &BTreeMap<RecordRef, CandidateToken>,
    external_tokens: &mut BTreeMap<RecordRef, RelatedEndpointToken>,
) -> DreamExistingEndpoint {
    if let Some(token) = candidate_tokens.get(&record) {
        return DreamExistingEndpoint::Candidate {
            token: token.clone(),
        };
    }
    let next_index = external_tokens.len();
    let token = external_tokens
        .entry(record)
        .or_insert_with(|| RelatedEndpointToken::for_index(next_index))
        .clone();
    DreamExistingEndpoint::External { token }
}

fn dream_evidence_lifecycle(value: EvidenceLifecycleTruth) -> DreamEvidenceLifecycle {
    match value {
        EvidenceLifecycleTruth::Direct => DreamEvidenceLifecycle::Direct,
        EvidenceLifecycleTruth::TerminalTurn { status, .. } => {
            DreamEvidenceLifecycle::TerminalTurn {
                status: status.into(),
            }
        }
    }
}

fn canonical_tool_evidence_text(
    tool: &ToolCallEntry,
    terminal_status: &str,
) -> anyhow::Result<String> {
    let exposed = project_tool_memory_exposure(tool);
    let exact = serde_json::to_string(&CanonicalToolEvidence {
        schema_version: 1,
        terminal_status,
        tool,
    })?;
    if exact.len() <= mmdb::native_memory::MAX_TEXT_BYTES {
        return Ok(exact);
    }
    // RuntimeStore remains the exact canonical receipt. The native projection
    // uses a bounded envelope containing only structural metadata and the
    // contract-approved safe projection, so one oversized payload cannot
    // dead-letter the durable memory queue.
    Ok(serde_json::to_string(&OversizedCanonicalToolEvidence {
        schema_version: 1,
        terminal_status: terminal_status.to_string(),
        tool_name: tool.tool_name.clone(),
        effect_class: tool.effect_contract.effect_class,
        outcome: tool.outcome,
        status: tool.status.clone(),
        started_at_ts: tool.started_at_ts,
        completed_at_ts: tool.completed_at_ts,
        supports_idempotency_key: tool.effect_contract.supports_idempotency_key,
        memory_exposure: tool.memory_exposure.clone(),
        exposed,
        payload_values_withheld: true,
        original_bytes: exact.len(),
        payload_digest: blake3::hash(exact.as_bytes()).to_hex().to_string(),
    })?)
}

fn evidence_model_view(class: EvidenceClass, exact_text: &str) -> String {
    if matches!(
        class,
        EvidenceClass::ToolObservation | EvidenceClass::ActionOutcome
    ) {
        return tool_model_view(exact_text);
    }
    bounded_model_text(exact_text)
}

fn tool_model_view(exact_text: &str) -> String {
    if let Ok(stored) = serde_json::from_str::<StoredCanonicalToolEvidence>(exact_text) {
        let exposed = project_tool_memory_exposure(&stored.tool);
        return serialize_tool_model_view(ToolInferenceView {
            schema_version: stored.schema_version,
            terminal_status: &stored.terminal_status,
            tool_name: &stored.tool.tool_name,
            effect_class: stored.tool.effect_contract.effect_class,
            outcome: stored.tool.outcome,
            status: &stored.tool.status,
            started_at_ts: stored.tool.started_at_ts,
            completed_at_ts: stored.tool.completed_at_ts,
            supports_idempotency_key: stored.tool.effect_contract.supports_idempotency_key,
            exposed,
            payload_values_withheld: true,
        });
    }
    if let Ok(stored) = serde_json::from_str::<OversizedCanonicalToolEvidence>(exact_text) {
        if !stored.payload_values_withheld
            || stored.original_bytes <= mmdb::native_memory::MAX_TEXT_BYTES
            || stored.payload_digest.is_empty()
            || stored.memory_exposure.validate().is_err()
            || stored.exposed.schema_version != stored.memory_exposure.schema_version()
        {
            return "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string();
        }
        return serialize_tool_model_view(ToolInferenceView {
            schema_version: stored.schema_version,
            terminal_status: &stored.terminal_status,
            tool_name: &stored.tool_name,
            effect_class: stored.effect_class,
            outcome: stored.outcome,
            status: &stored.status,
            started_at_ts: stored.started_at_ts,
            completed_at_ts: stored.completed_at_ts,
            supports_idempotency_key: stored.supports_idempotency_key,
            exposed: stored.exposed,
            payload_values_withheld: true,
        });
    }
    "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string()
}

fn serialize_tool_model_view(view: ToolInferenceView<'_>) -> String {
    match serde_json::to_string(&view) {
        Ok(text) if text.len() <= MAX_PIPELINE_MODEL_TEXT_BYTES => text,
        Ok(_) => {
            let structural = ToolInferenceView {
                exposed: ToolMemoryExposureView {
                    schema_version: view.exposed.schema_version,
                    contract_valid: view.exposed.contract_valid,
                    redacted_fields: view.exposed.redacted_fields,
                    missing_fields: view.exposed.missing_fields,
                    truncated: true,
                    ..ToolMemoryExposureView::default()
                },
                ..view
            };
            serde_json::to_string(&structural).unwrap_or_else(|_| {
                "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string()
            })
        }
        Err(_) => "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string(),
    }
}

fn project_tool_memory_exposure(tool: &ToolCallEntry) -> ToolMemoryExposureView {
    let contract = &tool.memory_exposure;
    let mut view = ToolMemoryExposureView {
        schema_version: contract.schema_version(),
        contract_valid: contract.validate().is_ok(),
        ..ToolMemoryExposureView::default()
    };
    if !view.contract_valid {
        return view;
    }

    let arguments = tool
        .arguments_json
        .as_deref()
        .and_then(parse_structured_tool_value);
    let result = tool
        .result_json
        .as_deref()
        .and_then(parse_structured_tool_value);
    let error = tool.error.as_deref().and_then(parse_structured_tool_value);
    for (source, pointers, target) in [
        (
            arguments.as_ref(),
            contract.argument_fields(),
            ExposureTarget::Arguments,
        ),
        (
            result.as_ref(),
            contract.result_fields(),
            ExposureTarget::Result,
        ),
        (
            error.as_ref(),
            contract.error_fields(),
            ExposureTarget::Error,
        ),
    ] {
        for pointer in pointers {
            if crate::memory::inference::label_looks_sensitive(pointer)
                || crate::memory::inference::text_looks_sensitive(pointer)
            {
                view.redacted_fields += 1;
                continue;
            }
            let Some(value) = source.and_then(|source| source.pointer(pointer)) else {
                view.missing_fields += 1;
                continue;
            };
            if json_value_looks_sensitive(value) {
                view.redacted_fields += 1;
                continue;
            }
            exposure_map_mut(&mut view, target).insert(pointer.clone(), value.clone());
            let aggregate_bytes = exposed_value_bytes(&view);
            if aggregate_bytes > contract.max_bytes() {
                exposure_map_mut(&mut view, target).remove(pointer);
                view.truncated = true;
                continue;
            }
            view.aggregate_bytes = aggregate_bytes;
        }
    }
    view
}

#[derive(Clone, Copy)]
enum ExposureTarget {
    Arguments,
    Result,
    Error,
}

fn exposure_map_mut(
    view: &mut ToolMemoryExposureView,
    target: ExposureTarget,
) -> &mut BTreeMap<String, serde_json::Value> {
    match target {
        ExposureTarget::Arguments => &mut view.arguments,
        ExposureTarget::Result => &mut view.result,
        ExposureTarget::Error => &mut view.error,
    }
}

fn exposed_value_bytes(view: &ToolMemoryExposureView) -> usize {
    serde_json::to_vec(&(&view.arguments, &view.result, &view.error))
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn parse_structured_tool_value(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str(text).ok()
}

fn json_value_looks_sensitive(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
        serde_json::Value::String(value) => crate::memory::inference::text_looks_sensitive(value),
        serde_json::Value::Array(values) => values.iter().any(json_value_looks_sensitive),
        serde_json::Value::Object(values) => values.iter().any(|(key, value)| {
            crate::memory::inference::label_looks_sensitive(key)
                || crate::memory::inference::text_looks_sensitive(key)
                || json_value_looks_sensitive(value)
        }),
    }
}

fn bounded_model_text(text: &str) -> String {
    if text.len() <= MAX_PIPELINE_MODEL_TEXT_BYTES {
        return text.to_string();
    }
    let marker = format!("\n[truncated; original_bytes={}]", text.len());
    let mut excerpt_end = MAX_PIPELINE_MODEL_TEXT_BYTES.saturating_sub(marker.len());
    while excerpt_end > 0 && !text.is_char_boundary(excerpt_end) {
        excerpt_end -= 1;
    }
    format!("{}{}", &text[..excerpt_end], marker)
}

fn proposal_receipt(header: &mmdb::native_memory::ProposalRevisionHeader) -> ProposalReceipt {
    ProposalReceipt {
        id: header.id,
        revision: header.revision,
        status: header.status,
    }
}

fn dream_claim_domain(value: ClaimDomain) -> DreamClaimDomain {
    match value {
        ClaimDomain::UserProfile => DreamClaimDomain::UserProfile,
        ClaimDomain::UserPreference => DreamClaimDomain::UserPreference,
        ClaimDomain::UserNote => DreamClaimDomain::UserNote,
        ClaimDomain::ExternalFact => DreamClaimDomain::ExternalFact,
        ClaimDomain::WorkspaceFact => DreamClaimDomain::WorkspaceFact,
        ClaimDomain::SessionContext => DreamClaimDomain::SessionContext,
        ClaimDomain::ArtifactContent => DreamClaimDomain::ArtifactContent,
        ClaimDomain::SystemFact => DreamClaimDomain::SystemFact,
        ClaimDomain::AssistantCommitment => DreamClaimDomain::AssistantCommitment,
    }
}

fn dream_entity_kind(value: EntityKind) -> DreamEntityKind {
    match value {
        EntityKind::Person => DreamEntityKind::Person,
        EntityKind::Organization => DreamEntityKind::Organization,
        EntityKind::Place => DreamEntityKind::Place,
        EntityKind::Work => DreamEntityKind::Work,
        EntityKind::Concept => DreamEntityKind::Concept,
        EntityKind::Artifact => DreamEntityKind::Artifact,
        EntityKind::Event => DreamEntityKind::Event,
        EntityKind::Other => DreamEntityKind::Other,
    }
}

fn dream_relation_kind(value: RelationKind) -> DreamRelationKind {
    match value {
        RelationKind::Supports => DreamRelationKind::Supports,
        RelationKind::Contradicts => DreamRelationKind::Contradicts,
        RelationKind::Supersedes => DreamRelationKind::Supersedes,
        RelationKind::About => DreamRelationKind::About,
        RelationKind::RefersTo => DreamRelationKind::RefersTo,
        RelationKind::DerivedFrom => DreamRelationKind::DerivedFrom,
        RelationKind::CanonicalizesTo => DreamRelationKind::CanonicalizesTo,
    }
}

fn review_finding_code(value: LawyerFindingCode) -> ReviewFindingCode {
    match value {
        LawyerFindingCode::EvidenceInsufficient => ReviewFindingCode::EvidenceInsufficient,
        LawyerFindingCode::EvidenceContradiction => ReviewFindingCode::EvidenceContradiction,
        LawyerFindingCode::ScopeMismatch => ReviewFindingCode::ScopeMismatch,
        LawyerFindingCode::TemporalConflict => ReviewFindingCode::TemporalConflict,
        LawyerFindingCode::DuplicateRecord => ReviewFindingCode::DuplicateRecord,
        LawyerFindingCode::UnsafeMutation => ReviewFindingCode::UnsafeMutation,
        LawyerFindingCode::AmbiguousIdentity => ReviewFindingCode::AmbiguousIdentity,
        LawyerFindingCode::UnsupportedChange => ReviewFindingCode::UnsupportedChange,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use async_trait::async_trait;
    use mmdb::native_memory::EvidenceClass;
    use mmdb::native_memory::{
        Actor, EvidenceLifecycle, MemoryDatabase, NewEvidence, OperationContext, RecallQuery,
        RecordRef, Scope, TemporalFacts,
    };
    use mmdb::StateStore;

    use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
    use crate::llm::router::LlmRouterTrait;
    use crate::llm::types::{AssistantMessage, ChatRequest, StopReason, TaskType};
    use crate::memory::inference::{
        DreamChange, DreamClaimDomain, DreamInput, DreamOutput, LawyerInput, LawyerOutput,
        LawyerVerdict, LlmMemoryInference, MemoryInference,
    };
    use crate::memory::system::TerminalTurnOutcome;
    use crate::runtime::conversation::{
        ConversationItemContent, ConversationItemRecord, ConversationStatus, ConversationTurnRecord,
    };
    use crate::runtime::graph::model::EffectClass;
    use crate::runtime::run::RunKind;
    use crate::runtime::store::RuntimeStore;
    use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};

    use super::*;

    const ARG_SECRET: &str = "ARG_SECRET_08f6d25b";
    const RESULT_SECRET: &str = "RESULT_SECRET_9a726cf1";
    const ERROR_SECRET: &str = "ERROR_SECRET_b961409c";
    const SECRET_POINTER_VALUE: &str = "pointer-value-9281";

    #[test]
    fn terminal_tool_evidence_classification_preserves_effect_uncertainty() {
        assert_eq!(
            classify_tool_evidence(ToolEffectContract::read_only(), ToolOutcome::Succeeded),
            EvidenceClass::ToolObservation
        );
        let interrupted = TerminalTurnOutcome::Interrupted {
            model_started: true,
        };
        assert_eq!(
            terminal_lifecycle_status(&interrupted),
            TerminalTurnStatus::Interrupted
        );
        assert_eq!(terminal_status_label(&interrupted), "interrupted");
        assert_eq!(
            classify_tool_evidence(
                ToolEffectContract::idempotent_write(),
                ToolOutcome::Succeeded
            ),
            EvidenceClass::ActionOutcome
        );
        assert_eq!(
            classify_tool_evidence(
                ToolEffectContract::non_idempotent_write(),
                ToolOutcome::EffectUnknown
            ),
            EvidenceClass::ActionOutcome
        );
        assert_eq!(
            classify_tool_evidence(
                ToolEffectContract::new(EffectClass::NonIdempotentWrite),
                ToolOutcome::RejectedBeforeDispatch
            ),
            EvidenceClass::ToolObservation
        );
    }

    #[test]
    fn tools_without_contract_expose_no_values_and_contract_bytes_are_hard_bounded() {
        let mut tool = ToolCallEntry {
            tool_call_id: "call".into(),
            session_id: "session".into(),
            turn_id: "turn".into(),
            tool_name: "weather".into(),
            effect_contract: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
            arguments_json: Some(serde_json::json!({"city": "Hangzhou"}).to_string()),
            result_json: Some(serde_json::json!({"summary": "sunny"}).to_string()),
            status: "completed".into(),
            outcome: Some(ToolOutcome::Succeeded),
            error: None,
            started_at_ts: 1,
            completed_at_ts: Some(2),
        };
        let exact = canonical_tool_evidence_text(&tool, "completed").unwrap();
        let provider_view = tool_model_view(&exact);
        assert!(!provider_view.contains("Hangzhou"));
        assert!(!provider_view.contains("sunny"));

        tool.memory_exposure = MemoryExposureContract::json_pointers(
            vec!["/city".into()],
            vec!["/summary".into()],
            vec![],
            32,
        )
        .unwrap();
        tool.arguments_json = Some(serde_json::json!({"city": "H".repeat(256)}).to_string());
        let projected = project_tool_memory_exposure(&tool);
        assert!(projected.truncated);
        assert!(projected.aggregate_bytes <= 32);
        assert!(!serde_json::to_string(&projected)
            .unwrap()
            .contains(&"H".repeat(64)));
    }

    #[tokio::test]
    async fn interrupted_terminal_truth_reaches_native_and_dream_without_collapse() {
        let (_temp, memory, runtime, inference, mut job, mut state) = create_fixture(false).await;
        job.terminal_outcome = TerminalTurnOutcome::Interrupted {
            model_started: true,
        };
        let worker = MemoryPipelineWorker::new(memory.clone(), runtime, inference.clone());

        worker.process(&job, &mut state, |_| Ok(())).await.unwrap();

        let tool = memory
            .inspect_evidence(state.source_evidence[1].id)
            .unwrap()
            .unwrap();
        assert!(matches!(
            tool.header.lifecycle,
            EvidenceLifecycleTruth::TerminalTurn {
                status: TerminalTurnStatus::Interrupted,
                ..
            }
        ));
        let dream = inference.dream_inputs.lock().unwrap()[0].clone();
        assert!(dream.evidence.iter().any(|item| matches!(
            item.lifecycle,
            DreamEvidenceLifecycle::TerminalTurn {
                status: crate::memory::inference::DreamTerminalStatus::Interrupted
            }
        )));
    }

    #[tokio::test]
    async fn custom_inference_receives_redacted_user_items_while_native_evidence_stays_exact() {
        const USER_SECRET: &str = "USER_SECRET_3c99e087";
        let (_temp, memory, runtime, inference, job, mut state) =
            create_fixture_with_user_text(false, USER_SECRET).await;
        let worker = MemoryPipelineWorker::new(memory.clone(), runtime, inference.clone());

        worker.process(&job, &mut state, |_| Ok(())).await.unwrap();

        let input = &inference.dream_inputs.lock().unwrap()[0];
        let user = input
            .evidence
            .iter()
            .find(|item| item.class == EvidenceClass::UserAssertion)
            .unwrap();
        assert_eq!(user.text, "[sensitive item withheld]");
        assert_eq!(
            memory
                .inspect_evidence(job.user_evidence_id)
                .unwrap()
                .unwrap()
                .text
                .as_deref(),
            Some(USER_SECRET)
        );
    }

    struct FakeInference {
        dream_calls: AtomicUsize,
        lawyer_calls: AtomicUsize,
        malformed: bool,
        dream_inputs: StdMutex<Vec<DreamInput>>,
        lawyer_inputs: StdMutex<Vec<LawyerInput>>,
    }

    struct SecretOutputInference;

    #[async_trait]
    impl MemoryInference for SecretOutputInference {
        async fn dream(&self, input: &DreamInput) -> anyhow::Result<DreamOutput> {
            Ok(DreamOutput {
                changes: vec![DreamChange::CreateClaim {
                    draft: input.draft_tokens[0].clone(),
                    domain: DreamClaimDomain::UserPreference,
                    proposition: "MODEL_SECRET_955cf20a".into(),
                    evidence: vec![input.evidence[0].token.clone()],
                }],
            })
        }

        async fn lawyer(&self, _input: &LawyerInput) -> anyhow::Result<LawyerOutput> {
            anyhow::bail!("unsafe Dream output must be rejected before Lawyer")
        }
    }

    #[async_trait]
    impl MemoryInference for FakeInference {
        async fn dream(&self, input: &DreamInput) -> anyhow::Result<DreamOutput> {
            self.dream_calls.fetch_add(1, Ordering::SeqCst);
            self.dream_inputs.lock().unwrap().push(input.clone());
            if self.malformed {
                anyhow::bail!("malformed Dream output")
            }
            let source = input
                .evidence
                .iter()
                .find(|item| item.class == EvidenceClass::UserAssertion)
                .unwrap();
            Ok(DreamOutput {
                changes: vec![DreamChange::CreateClaim {
                    draft: input.draft_tokens[0].clone(),
                    domain: DreamClaimDomain::UserPreference,
                    proposition: "The user prefers jasmine tea".into(),
                    evidence: vec![source.token.clone()],
                }],
            })
        }

        async fn lawyer(&self, input: &LawyerInput) -> anyhow::Result<LawyerOutput> {
            self.lawyer_calls.fetch_add(1, Ordering::SeqCst);
            self.lawyer_inputs.lock().unwrap().push(input.clone());
            Ok(LawyerOutput {
                verdict: LawyerVerdict::NeedsUser,
                findings: vec![crate::memory::inference::LawyerFinding {
                    code: crate::memory::inference::LawyerFindingCode::EvidenceInsufficient,
                    change_index: Some(0),
                    pins: vec![crate::memory::inference::LawyerPin::Evidence {
                        token: input.dream.evidence[0].token.clone(),
                    }],
                }],
            })
        }
    }

    async fn create_fixture(
        malformed: bool,
    ) -> (
        tempfile::TempDir,
        Arc<MemoryDatabase>,
        Arc<RuntimeStore>,
        Arc<FakeInference>,
        PipelineJob,
        DurablePipelineState,
    ) {
        create_fixture_with_user_text(malformed, "I prefer jasmine tea").await
    }

    async fn create_fixture_with_user_text(
        malformed: bool,
        user_text: &str,
    ) -> (
        tempfile::TempDir,
        Arc<MemoryDatabase>,
        Arc<RuntimeStore>,
        Arc<FakeInference>,
        PipelineJob,
        DurablePipelineState,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let memory = Arc::new(MemoryDatabase::create(temp.path().join("memory")).unwrap());
        let runtime = Arc::new(RuntimeStore::new(Arc::new(
            StateStore::open_path(
                temp.path().join("runtime"),
                0,
                &crate::runtime::store::runtime_store_format(),
            )
            .unwrap(),
        )));
        let user = memory
            .capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: user_text.into(),
                },
            )
            .unwrap();
        let recalled = memory
            .recall(RecallQuery {
                text: "jasmine tea".into(),
                scopes: vec![Scope::Personal],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 25,
            })
            .unwrap();

        runtime
            .record_tool_call_start_with_memory_exposure(
                "session-1",
                "run-1",
                "tool-1",
                "secret_tool",
                &serde_json::json!({
                    "safeCity": "Hangzhou",
                    "privateArgument": ARG_SECRET,
                    "safeObject": {"password": ARG_SECRET},
                    "api/key": SECRET_POINTER_VALUE
                }),
                ToolEffectContract::idempotent_write().with_idempotency_key_support(),
                MemoryExposureContract::json_pointers(
                    vec![
                        "/safeCity".into(),
                        "/privateArgument".into(),
                        "/safeObject".into(),
                        "/api~1key".into(),
                    ],
                    vec!["/safeWeather".into(), "/privateResult".into()],
                    vec!["/safeCode".into(), "/privateError".into()],
                    512,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        runtime
            .record_tool_call_end(
                "tool-1",
                &serde_json::json!({
                    "safeWeather": "sunny",
                    "privateResult": RESULT_SECRET
                })
                .to_string(),
                ToolOutcome::EffectUnknown,
                Some(
                    &serde_json::json!({
                        "safeCode": "timeout",
                        "privateError": ERROR_SECRET
                    })
                    .to_string(),
                ),
            )
            .await
            .unwrap();

        let mut turn = ConversationTurnRecord::new(
            "session-1",
            "run-1",
            RunKind::Chat,
            "I prefer jasmine tea",
        );
        turn.status = ConversationStatus::Completed;
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "assistant-1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 100,
            completed_at_ts: Some(101),
            content: ConversationItemContent::AssistantMessage {
                text: "I will remember that you prefer jasmine tea.".into(),
            },
        });
        runtime.upsert_conversation_turn(&turn).await.unwrap();

        let inference = Arc::new(FakeInference {
            dream_calls: AtomicUsize::new(0),
            lawyer_calls: AtomicUsize::new(0),
            malformed,
            dream_inputs: StdMutex::new(Vec::new()),
            lawyer_inputs: StdMutex::new(Vec::new()),
        });
        let job = PipelineJob::terminal(
            "session-1",
            "run-1",
            user.id,
            recalled.case_id,
            TerminalTurnOutcome::Completed {
                committed_assistant_message_id: Some("assistant-1".into()),
            },
            vec!["tool-1".into()],
        );
        let state = DurablePipelineState::new(job.source_job_id());
        (temp, memory, runtime, inference, job, state)
    }

    #[tokio::test]
    async fn crash_after_each_native_mutation_converges_without_recalling_models() {
        for crash_after in 1..=4 {
            let (_temp, memory, runtime, inference, job, mut state) = create_fixture(false).await;
            let worker = MemoryPipelineWorker::new(memory.clone(), runtime, inference.clone());
            let mut mutation_checkpoints = 0;
            let first = worker
                .process(&job, &mut state, |next| {
                    if next.follows_native_mutation() {
                        mutation_checkpoints += 1;
                        if mutation_checkpoints == crash_after {
                            anyhow::bail!("simulated process death")
                        }
                    }
                    Ok(())
                })
                .await;
            assert!(first.is_err(), "crash point {crash_after} was not reached");

            worker.process(&job, &mut state, |_| Ok(())).await.unwrap();
            assert!(state.is_complete());
            let proposal = memory
                .proposal_by_source_job(job.source_job_id())
                .unwrap()
                .unwrap();
            assert_eq!(
                proposal.header.status,
                mmdb::native_memory::ProposalStatus::NeedsUser
            );
            assert_eq!(inference.dream_calls.load(Ordering::SeqCst), 1);
            assert_eq!(inference.lawyer_calls.load(Ordering::SeqCst), 1);
            assert!(memory
                .recall(RecallQuery {
                    text: "user prefers jasmine tea".into(),
                    scopes: vec![Scope::Personal],
                    observed_from_ms: None,
                    observed_to_ms: None,
                    valid_at_ms: None,
                    limit: 25,
                })
                .unwrap()
                .citations
                .iter()
                .all(|citation| !matches!(
                    citation.record,
                    RecordRef::Claim(_) | RecordRef::Entity(_) | RecordRef::SemanticRelation(_)
                )));
        }
    }

    #[tokio::test]
    async fn pipeline_replay_never_repins_terminal_evidence_purged_after_capture() {
        let (_temp, memory, runtime, inference, job, mut state) = create_fixture(false).await;
        let worker = MemoryPipelineWorker::new(memory.clone(), runtime.clone(), inference);
        let user = memory
            .inspect_evidence(job.user_evidence_id)
            .unwrap()
            .unwrap();
        let planned = worker
            .terminal_evidence(&job, user.header.temporal.observed_at_ms)
            .await
            .unwrap();
        let source = &planned[0];
        let operation = OperationContext {
            id: deterministic_operation_id(
                b"miumiu.memory.pipeline.capture.v1\0",
                job.source_job_id,
                source.key.as_bytes(),
            ),
            actor: Actor::System,
        };
        let captured = memory
            .capture_evidence(
                operation,
                NewEvidence {
                    class: source.class,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(source.observed_at_ms),
                    lifecycle: EvidenceLifecycle::TerminalTurn {
                        source_event_id: source_event_id(job.source_job_id, &source.key),
                        status: source.lifecycle_status,
                    },
                    text: source.text.clone(),
                },
            )
            .unwrap();
        let preview = memory
            .preview_purge(Actor::Operator, RecordRef::Evidence(captured.id))
            .unwrap();
        memory
            .commit_purge(OperationContext::new(Actor::Operator), preview)
            .unwrap();

        let error = worker
            .process(&job, &mut state, |_| Ok(()))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("unavailable"));
        assert!(runtime
            .state()
            .get(
                "assistant_memory.evidence_sources.v1",
                captured.id.to_string().as_bytes(),
            )
            .unwrap()
            .is_none());
        assert_eq!(state.source_evidence.len(), 1);
    }

    #[tokio::test]
    async fn malformed_dream_output_creates_no_proposal_or_semantic_record() {
        let (_temp, memory, runtime, inference, job, mut state) = create_fixture(true).await;
        let worker = MemoryPipelineWorker::new(memory.clone(), runtime, inference);
        assert!(worker.process(&job, &mut state, |_| Ok(())).await.is_err());
        assert!(memory
            .proposal_by_source_job(job.source_job_id())
            .unwrap()
            .is_none());
        assert!(memory
            .recall(RecallQuery {
                text: "user prefers jasmine tea".into(),
                scopes: vec![Scope::Personal],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 25,
            })
            .unwrap()
            .citations
            .iter()
            .all(|citation| !matches!(
                citation.record,
                RecordRef::Claim(_) | RecordRef::Entity(_) | RecordRef::SemanticRelation(_)
            )));
    }

    #[tokio::test]
    async fn custom_inference_secret_output_never_enters_a_native_proposal() {
        let (_temp, memory, runtime, _inference, job, mut state) = create_fixture(false).await;
        let worker =
            MemoryPipelineWorker::new(memory.clone(), runtime, Arc::new(SecretOutputInference));

        assert!(worker.process(&job, &mut state, |_| Ok(())).await.is_err());
        assert!(memory
            .proposal_by_source_job(job.source_job_id())
            .unwrap()
            .is_none());
    }

    #[test]
    fn relation_candidates_expose_tokenized_endpoints_and_temporal_state() {
        use mmdb::native_memory::{NewSemanticRelation, RememberUserClaim};

        let temp = tempfile::tempdir().unwrap();
        let memory = MemoryDatabase::create(temp.path().join("memory")).unwrap();
        let first = memory
            .remember_user_claim(
                OperationContext::new(Actor::User),
                RememberUserClaim {
                    domain: ClaimDomain::UserNote,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(10),
                    evidence_text: "first note".into(),
                    proposition: "first note".into(),
                },
            )
            .unwrap();
        let second = memory
            .remember_user_claim(
                OperationContext::new(Actor::User),
                RememberUserClaim {
                    domain: ClaimDomain::UserNote,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(20),
                    evidence_text: "second note".into(),
                    proposition: "second note".into(),
                },
            )
            .unwrap();
        let relation = memory
            .create_semantic_relation(
                OperationContext::new(Actor::System),
                NewSemanticRelation {
                    from: RecordRef::Claim(first.claim.id),
                    to: RecordRef::Claim(second.claim.id),
                    kind: RelationKind::Contradicts,
                    scope: Scope::Personal,
                    evidence_ids: vec![first.evidence.id, second.evidence.id],
                    qualifier: Some("notes conflict".into()),
                },
            )
            .unwrap();
        let record = memory
            .inspect(
                RecordRef::SemanticRelation(relation.id),
                RevisionSelector::Exact(relation.revision),
            )
            .unwrap()
            .unwrap();
        let tokens = BTreeMap::from([
            (
                RecordRef::Claim(first.claim.id),
                CandidateToken::for_index(0),
            ),
            (
                RecordRef::Claim(second.claim.id),
                CandidateToken::for_index(1),
            ),
        ]);

        let projection = candidate_projection(record, &tokens, &mut BTreeMap::new()).unwrap();

        assert_eq!(projection.kind, CandidateKind::SemanticRelation);
        assert_eq!(projection.state, DreamRecordState::Active);
        assert!(projection.temporal.observed_at_ms > 0);
        let relation = projection.relation.unwrap();
        assert_eq!(relation.kind, DreamRelationKind::Contradicts);
        assert_eq!(
            relation.from,
            DreamExistingEndpoint::Candidate {
                token: CandidateToken::for_index(0)
            }
        );
        assert_eq!(
            relation.to,
            DreamExistingEndpoint::Candidate {
                token: CandidateToken::for_index(1)
            }
        );
    }

    struct CapturingRouter {
        requests: StdMutex<Vec<ChatRequest>>,
    }

    #[async_trait]
    impl LlmRouterTrait for CapturingRouter {
        async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
            let response = match request.task_type {
                TaskType::MemoryDream => {
                    r#"{"changes":[{"type":"create_claim","draft":"d0","domain":"user_preference","proposition":"The user prefers jasmine tea","evidence":["e0"]}]}"#
                }
                TaskType::MemoryLawyer => {
                    r#"{"verdict":"needs_user","findings":[{"code":"evidence_insufficient","changeIndex":0,"pins":[{"source":"evidence","token":"e0"}]}]}"#
                }
                other => anyhow::bail!("unexpected route {other:?}"),
            };
            self.requests.lock().unwrap().push(request);
            Ok(AssistantMessage {
                usage: None,
                content: Some(response.to_string()),
                tool_calls: Vec::new(),
                stop_reason: StopReason::Stop,
            })
        }

        async fn run_agent(&self, _params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
            anyhow::bail!("memory inference must not enter the agent loop")
        }
    }

    #[tokio::test]
    async fn exact_tool_payload_stays_native_and_never_reaches_dream_or_lawyer_router() {
        let (_temp, memory, runtime, _inference, job, mut state) = create_fixture(false).await;
        let expected_tool_ms = runtime
            .get_tool_call("tool-1")
            .await
            .unwrap()
            .unwrap()
            .completed_at_ts
            .unwrap();
        let router = Arc::new(CapturingRouter {
            requests: StdMutex::new(Vec::new()),
        });
        let worker = MemoryPipelineWorker::new(
            memory.clone(),
            runtime,
            Arc::new(LlmMemoryInference::trusted_for_test(router.clone())),
        );

        worker.process(&job, &mut state, |_| Ok(())).await.unwrap();

        let exact_record = memory
            .inspect_evidence(state.source_evidence[1].id)
            .unwrap()
            .unwrap();
        assert_eq!(
            exact_record.header.temporal.observed_at_ms,
            epoch_millis_u64_to_i64(expected_tool_ms)
        );
        let exact = exact_record.text.unwrap();
        for secret in [ARG_SECRET, RESULT_SECRET, ERROR_SECRET] {
            assert!(exact.contains(secret), "native evidence lost `{secret}`");
        }

        let requests = router.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            let routed = serde_json::to_string(request).unwrap();
            assert!(routed.contains("secret_tool"));
            for safe in ["Hangzhou", "sunny", "timeout"] {
                assert!(
                    routed.contains(safe),
                    "router request dropped safe field `{safe}`"
                );
            }
            assert!(routed.contains("redactedFields"));
            assert!(routed.contains("supportsIdempotencyKey"));
            for secret in [ARG_SECRET, RESULT_SECRET, ERROR_SECRET] {
                assert!(!routed.contains(secret), "router request leaked `{secret}`");
            }
            assert!(!routed.contains(SECRET_POINTER_VALUE));
        }
        let assistant_record = memory
            .inspect_evidence(state.source_evidence[2].id)
            .unwrap()
            .unwrap();
        assert_eq!(assistant_record.header.temporal.observed_at_ms, 101);

        let durable = serde_json::to_string(&state).unwrap();
        for forbidden in [
            ARG_SECRET,
            RESULT_SECRET,
            ERROR_SECRET,
            "I prefer jasmine tea",
            "The user prefers jasmine tea",
            "secret_tool",
        ] {
            assert!(
                !durable.contains(forbidden),
                "durable outbox state leaked `{forbidden}`"
            );
        }
    }

    #[tokio::test]
    async fn oversized_unicode_and_many_tool_outcomes_use_a_bounded_model_view() {
        let (_temp, memory, runtime, inference, _job, _state) = create_fixture(false).await;
        let huge_user = "茶🫖".repeat(5_000);
        let user = memory
            .capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: huge_user.clone(),
                },
            )
            .unwrap();
        let recalled = memory
            .recall(RecallQuery {
                text: "bounded unicode model view".into(),
                scopes: vec![Scope::Personal],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 25,
            })
            .unwrap();

        let mut tool_ids = vec!["tool-1".to_string()];
        for index in 0..70 {
            let id = format!("tool-many-{index:03}");
            let payload = if index == 69 {
                format!(
                    "PAYLOAD_SECRET_{index:03}{}",
                    "z".repeat(mmdb::native_memory::MAX_TEXT_BYTES + 1_024)
                )
            } else {
                format!("PAYLOAD_SECRET_{index:03}")
            };
            runtime
                .record_tool_call_start(
                    "session-1",
                    "run-1",
                    &id,
                    "bulk_tool",
                    &serde_json::json!({"payload": payload}),
                    ToolEffectContract::read_only(),
                )
                .await
                .unwrap();
            runtime
                .record_tool_call_end(
                    &id,
                    &serde_json::json!({"echo": payload}).to_string(),
                    ToolOutcome::Succeeded,
                    None,
                )
                .await
                .unwrap();
            tool_ids.push(id);
        }
        let job = PipelineJob::terminal(
            "session-1",
            "run-1",
            user.id,
            recalled.case_id,
            TerminalTurnOutcome::Completed {
                committed_assistant_message_id: Some("assistant-1".into()),
            },
            tool_ids,
        );
        let mut state = DurablePipelineState::new(job.source_job_id());
        let worker = MemoryPipelineWorker::new(memory.clone(), runtime.clone(), inference.clone());

        worker.process(&job, &mut state, |_| Ok(())).await.unwrap();

        assert!(state.is_complete());
        assert_eq!(state.source_evidence.len(), 73);
        let dream = inference.dream_inputs.lock().unwrap()[0].clone();
        assert_eq!(dream.evidence.len(), MAX_INFERENCE_EVIDENCE);
        assert_eq!(dream.evidence[0].class, EvidenceClass::UserAssertion);
        assert!(dream.evidence[0].text.len() <= MAX_PIPELINE_MODEL_TEXT_BYTES);
        assert!(dream.evidence[0].text.contains("original_bytes="));
        assert!(dream.evidence[0]
            .text
            .is_char_boundary(dream.evidence[0].text.len()));
        let assistant = dream.evidence.last().unwrap();
        assert_eq!(assistant.class, EvidenceClass::AssistantCommitment);
        assert_eq!(
            assistant.text,
            "I will remember that you prefer jasmine tea."
        );

        let exact_user = memory.inspect_evidence(user.id).unwrap().unwrap();
        assert_eq!(exact_user.text.as_deref(), Some(huge_user.as_str()));
        let exact_oversized_tool = runtime
            .get_tool_call("tool-many-069")
            .await
            .unwrap()
            .unwrap();
        assert!(exact_oversized_tool
            .arguments_json
            .as_deref()
            .unwrap()
            .contains("PAYLOAD_SECRET_069"));
        assert!(exact_oversized_tool
            .result_json
            .as_deref()
            .unwrap()
            .contains("PAYLOAD_SECRET_069"));
        let oversized_projection = state
            .source_evidence
            .iter()
            .filter_map(|pin| memory.inspect_evidence(pin.id).ok().flatten())
            .filter_map(|record| record.text)
            .find(|text| text.contains("\"payloadValuesWithheld\":true"))
            .unwrap();
        assert!(oversized_projection.len() <= mmdb::native_memory::MAX_TEXT_BYTES);
        assert!(oversized_projection.contains("\"originalBytes\":"));
        let proposal = memory
            .proposal_by_source_job(job.source_job_id())
            .unwrap()
            .unwrap();
        assert_eq!(proposal.source_evidence.len(), MAX_INFERENCE_EVIDENCE);
        assert_eq!(proposal.source_evidence[0].id, user.id);
        let assistant_pin = state.source_evidence.last().unwrap();
        assert!(proposal
            .source_evidence
            .iter()
            .any(|pin| pin == assistant_pin));
    }

    #[test]
    fn durable_pipeline_state_is_content_free() {
        let state = DurablePipelineState::new(source_job_id_for_run("secret-run"));
        let encoded = serde_json::to_string(&state).unwrap();

        for secret in [
            "I prefer jasmine tea",
            "save_preference",
            "tool argument secret",
            "tool result secret",
            "assistant commitment",
            "proposition",
        ] {
            assert!(!encoded.contains(secret), "outbox leaked `{secret}`");
        }
    }
}
