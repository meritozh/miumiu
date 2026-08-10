//! Versioned, MiuMiu-owned HTTP protocol for local memory administration.
//!
//! The application command and response enums are deliberately kept behind
//! this adapter.  In particular, exact artifact/source bytes never appear in
//! the generic JSON envelope; they use the dedicated streaming routes.
//! Existing v1 operation names, result names, and locked nested field sets must
//! not change in place. Any shape change requires an explicit adapter and API
//! version bump.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::memory::system::{
    MemoryOutboxJob, MemoryRecallBatch, MemoryResponse, OperatorMemoryCommand, ProposalQueue,
    ProposalQueueEntry, PurgeSelector, UserClaimDomain,
};
use crate::runtime::memory_record::{parse_record_ref, record_ref_label};
use mmdb::native_memory::{
    ArtifactCollectionId, ArtifactCollectionReceipt, ArtifactLocator, ArtifactPassageBatchReceipt,
    ArtifactPassageId, ArtifactPassageReceipt, ArtifactRange, ArtifactSnapshotId,
    ArtifactSnapshotReceipt, ClaimId, EvidenceId, EvidenceReceipt, InspectedRecord,
    NewArtifactPassage, OperationId, ProposalAdjudicationReceipt, ProposalDecision, ProposalId,
    ProposalReviewCaseId, RecallCaseId, RecallFeedback, RecallFeedbackKind, RecordRef,
    RecordRevisionPin, RelationId,
};

pub const MEMORY_OPERATOR_API_VERSION: &str = "miumiu.memory-operator.v1";
pub const MEMORY_OPERATOR_CAPABILITY_HEADER: &str = "x-miumiu-memory-capability";
pub const MEMORY_API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const MEMORY_REQUEST_ID_HEADER: &str = "x-miumiu-request-id";
pub const MEMORY_OPERATION_ID_HEADER: &str = "x-miumiu-operation-id";
pub const MEMORY_COLLECTION_ID_HEADER: &str = "x-miumiu-collection-id";
pub const MEMORY_EXPECTED_REVISION_HEADER: &str = "x-miumiu-expected-revision";
pub const MEMORY_OBSERVED_AT_HEADER: &str = "x-miumiu-observed-at-ms";
pub const MEMORY_CONTENT_DIGEST_HEADER: &str = "x-miumiu-content-digest";
pub const MEMORY_SOURCE_SESSION_HEADER: &str = "x-miumiu-source-session";
pub const MEMORY_SOURCE_RUN_HEADER: &str = "x-miumiu-source-run";
pub const MEMORY_SOURCE_STATE_REVISION_HEADER: &str = "x-miumiu-source-state-revision";

const MAX_CAPABILITY_BYTES: u64 = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryOperatorRequestV1 {
    pub api_version: String,
    pub request_id: String,
    pub operation: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryOperatorResponseV1 {
    pub api_version: String,
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl MemoryOperatorRequestV1 {
    pub fn from_application(command: &OperatorMemoryCommand) -> anyhow::Result<Self> {
        let (operation, arguments) = encode_command(command)?;
        Ok(Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id: uuid::Uuid::new_v4().to_string(),
            operation: operation.to_string(),
            arguments,
        })
    }

    pub fn into_application(self) -> anyhow::Result<(String, OperatorMemoryCommand)> {
        validate_envelope(&self.api_version, &self.request_id)?;
        let command = decode_command(&self.operation, self.arguments)?;
        Ok((self.request_id, command))
    }
}

impl MemoryOperatorResponseV1 {
    pub fn success(request_id: String, response: &MemoryResponse) -> anyhow::Result<Self> {
        validate_request_id(&request_id)?;
        let (result_type, result) = encode_response(response)?;
        Ok(Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id,
            ok: true,
            result_type: Some(result_type.to_string()),
            result: Some(result),
            error: None,
        })
    }

    pub fn failure(request_id: String, error: String) -> Self {
        Self {
            api_version: MEMORY_OPERATOR_API_VERSION.to_string(),
            request_id,
            ok: false,
            result_type: None,
            result: None,
            error: Some(error),
        }
    }

    pub fn into_application(self) -> anyhow::Result<MemoryResponse> {
        validate_envelope(&self.api_version, &self.request_id)?;
        if !self.ok {
            anyhow::bail!(
                "memory operator request failed: {}",
                self.error
                    .unwrap_or_else(|| "unknown daemon error".to_string())
            );
        }
        anyhow::ensure!(
            self.error.is_none(),
            "successful response contained an error"
        );
        let result_type = self
            .result_type
            .ok_or_else(|| anyhow::anyhow!("successful response is missing resultType"))?;
        let result = self
            .result
            .ok_or_else(|| anyhow::anyhow!("successful response is missing result"))?;
        decode_response(&result_type, result)
    }
}

pub fn load_or_create_capability(path: &Path) -> anyhow::Result<String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no parent"))?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "cannot create memory operator capability directory `{}`",
            parent.display()
        )
    })?;

    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no file name"))?
        .to_string_lossy();
    let staging = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let capability = format!(
        "{}.{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut staged = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staging)
        .with_context(|| format!("cannot stage capability beside `{}`", path.display()))?;
    staged.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    staged.write_all(capability.as_bytes())?;
    staged.write_all(b"\n")?;
    staged.sync_all()?;
    drop(staged);

    match std::fs::hard_link(&staging, path) {
        Ok(()) => {
            std::fs::remove_file(&staging)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(capability)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&staging)?;
            read_capability(path)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staging);
            Err(error).with_context(|| {
                format!(
                    "cannot install memory operator capability `{}`",
                    path.display()
                )
            })
        }
    }
}

pub fn read_capability(path: &Path) -> anyhow::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| {
            format!(
                "cannot open memory operator capability `{}`",
                path.display()
            )
        })?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file(),
        "memory operator capability is not a regular file"
    );
    anyhow::ensure!(
        metadata.permissions().mode() & 0o777 == 0o600,
        "memory operator capability must have mode 0600"
    );
    anyhow::ensure!(
        metadata.len() > 0 && metadata.len() <= MAX_CAPABILITY_BYTES,
        "memory operator capability has an invalid length"
    );
    let mut value = String::new();
    file.take(MAX_CAPABILITY_BYTES + 1)
        .read_to_string(&mut value)?;
    let value = value.trim();
    anyhow::ensure!(
        (32..=128).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "memory operator capability has an invalid format"
    );
    Ok(value.to_string())
}

pub fn capability_matches(expected: &str, presented: &str) -> bool {
    blake3::hash(expected.as_bytes()) == blake3::hash(presented.as_bytes())
}

pub fn digest_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn encode_response(response: &MemoryResponse) -> anyhow::Result<(&'static str, Value)> {
    Ok(match response {
        MemoryResponse::Recall { batch } => (
            "recall",
            json!({"batch": encode_locked(batch, validate_recall_batch_v1)?}),
        ),
        MemoryResponse::Remembered {
            evidence_id,
            evidence_revision,
            claim_id,
            claim_revision,
        } => (
            "remembered",
            json!({
                "evidence": record_ref_label(RecordRef::Evidence(*evidence_id)),
                "evidenceRevision": evidence_revision,
                "claim": record_ref_label(RecordRef::Claim(*claim_id)),
                "claimRevision": claim_revision,
            }),
        ),
        MemoryResponse::Inspected { record } => (
            "inspected",
            json!({"record": encode_locked(record.as_ref(), validate_inspected_record_v1)?}),
        ),
        MemoryResponse::Corrected {
            correction_evidence_id,
            superseded_claim_id,
            superseded_claim_revision,
            replacement_claim_id,
            replacement_claim_revision,
            supersedes_relation_id,
            supersedes_relation_revision,
            invalidation_count,
        } => (
            "corrected",
            json!({
                "correctionEvidence": record_ref_label(RecordRef::Evidence(*correction_evidence_id)),
                "supersededClaim": record_ref_label(RecordRef::Claim(*superseded_claim_id)),
                "supersededClaimRevision": superseded_claim_revision,
                "replacementClaim": record_ref_label(RecordRef::Claim(*replacement_claim_id)),
                "replacementClaimRevision": replacement_claim_revision,
                "supersedesRelation": record_ref_label(RecordRef::SemanticRelation(*supersedes_relation_id)),
                "supersedesRelationRevision": supersedes_relation_revision,
                "invalidationCount": invalidation_count,
            }),
        ),
        MemoryResponse::ProposalSubmitted {
            proposal_id,
            proposal_revision,
            evidence_id,
        } => (
            "proposal_submitted",
            json!({
                "proposal": record_ref_label(RecordRef::Proposal(*proposal_id)),
                "proposalRevision": proposal_revision,
                "evidence": record_ref_label(RecordRef::Evidence(*evidence_id)),
            }),
        ),
        MemoryResponse::Retraction { record, revision } => (
            "retraction",
            json!({"record": record_ref_label(*record), "revision": revision}),
        ),
        MemoryResponse::PurgePreview {
            preview_token,
            target,
            payloads_to_make_unavailable,
            invalidation_count,
            expires_at_ms,
        } => (
            "purge_preview",
            json!({
                "previewToken": preview_token,
                "target": record_ref_label(*target),
                "payloadsToMakeUnavailable": payloads_to_make_unavailable,
                "invalidationCount": invalidation_count,
                "expiresAtMs": expires_at_ms,
            }),
        ),
        MemoryResponse::PurgeCommitted {
            target,
            invalidated_count,
            payloads_made_unavailable,
        } => (
            "purge_committed",
            json!({
                "target": record_ref_label(*target),
                "invalidatedCount": invalidated_count,
                "payloadsMadeUnavailable": payloads_made_unavailable,
            }),
        ),
        MemoryResponse::Reconciled { pending_jobs } => {
            ("reconciled", json!({"pendingJobs": pending_jobs}))
        }
        MemoryResponse::OutboxJobs { jobs } => (
            "outbox_jobs",
            json!({"jobs": encode_locked(jobs, validate_outbox_jobs_v1)?}),
        ),
        MemoryResponse::OutboxJobRetried { operation_id, job } => (
            "outbox_job_retried",
            json!({
                "operationId": operation_id.to_string(),
                "job": encode_locked(job, validate_outbox_job_v1)?,
            }),
        ),
        MemoryResponse::OutboxJobDiscarded { operation_id, job } => (
            "outbox_job_discarded",
            json!({
                "operationId": operation_id.to_string(),
                "job": encode_locked(job, validate_outbox_job_v1)?,
            }),
        ),
        MemoryResponse::Proposals { queue, entries } => (
            "proposals",
            json!({
                "queue": encode_queue(*queue),
                "entries": encode_locked(entries, validate_proposal_entries_v1)?,
            }),
        ),
        MemoryResponse::ProposalAdjudicated { receipt } => (
            "proposal_adjudicated",
            json!({
                "receipt": encode_locked(receipt, validate_proposal_adjudication_v1)?,
            }),
        ),
        MemoryResponse::RecallFeedbackRecorded { feedback } => (
            "recall_feedback_recorded",
            json!({
                "feedback": encode_locked(feedback, validate_recall_feedback_v1)?,
            }),
        ),
        MemoryResponse::ArtifactCollectionCreated { receipt } => (
            "artifact_collection_created",
            json!({"receipt": encode_artifact_collection_receipt(receipt)}),
        ),
        MemoryResponse::ArtifactSnapshotImported { receipt } => (
            "artifact_snapshot_imported",
            json!({"receipt": encode_artifact_snapshot_receipt(receipt)}),
        ),
        MemoryResponse::ArtifactPassagesCreated { receipt } => (
            "artifact_passages_created",
            json!({"receipt": encode_artifact_passage_batch_receipt(receipt)}),
        ),
        MemoryResponse::ArtifactSnapshotMaterialized { .. }
        | MemoryResponse::EvidenceSourceResolved { .. } => {
            anyhow::bail!("exact memory bytes require the dedicated streaming API")
        }
        MemoryResponse::Unsupported { operation, reason } => (
            "unsupported",
            json!({"operation": operation, "reason": reason}),
        ),
    })
}

fn decode_response(result_type: &str, result: Value) -> anyhow::Result<MemoryResponse> {
    let object = result
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("memory operator result must be an object"))?;
    Ok(match result_type {
        "recall" => MemoryResponse::Recall {
            batch: decode_locked_field::<MemoryRecallBatch>(
                object,
                "batch",
                validate_recall_batch_v1,
            )?,
        },
        "remembered" => MemoryResponse::Remembered {
            evidence_id: evidence_id(object, "evidence")?,
            evidence_revision: u64_value(object, "evidenceRevision")?,
            claim_id: claim_id(object, "claim")?,
            claim_revision: u64_value(object, "claimRevision")?,
        },
        "inspected" => MemoryResponse::Inspected {
            record: Box::new(decode_locked_field::<InspectedRecord>(
                object,
                "record",
                validate_inspected_record_v1,
            )?),
        },
        "corrected" => MemoryResponse::Corrected {
            correction_evidence_id: evidence_id(object, "correctionEvidence")?,
            superseded_claim_id: claim_id(object, "supersededClaim")?,
            superseded_claim_revision: u64_value(object, "supersededClaimRevision")?,
            replacement_claim_id: claim_id(object, "replacementClaim")?,
            replacement_claim_revision: u64_value(object, "replacementClaimRevision")?,
            supersedes_relation_id: relation_id(object, "supersedesRelation")?,
            supersedes_relation_revision: u64_value(object, "supersedesRelationRevision")?,
            invalidation_count: usize_value(object, "invalidationCount")?,
        },
        "proposal_submitted" => MemoryResponse::ProposalSubmitted {
            proposal_id: proposal_id(object, "proposal")?,
            proposal_revision: u64_value(object, "proposalRevision")?,
            evidence_id: evidence_id(object, "evidence")?,
        },
        "retraction" => MemoryResponse::Retraction {
            record: record(object, "record")?,
            revision: u64_value(object, "revision")?,
        },
        "purge_preview" => MemoryResponse::PurgePreview {
            preview_token: string(object, "previewToken")?,
            target: record(object, "target")?,
            payloads_to_make_unavailable: u32::try_from(u64_value(
                object,
                "payloadsToMakeUnavailable",
            )?)
            .context("purge payload count exceeds u32")?,
            invalidation_count: usize_value(object, "invalidationCount")?,
            expires_at_ms: i64_value(object, "expiresAtMs")?,
        },
        "purge_committed" => MemoryResponse::PurgeCommitted {
            target: record(object, "target")?,
            invalidated_count: usize_value(object, "invalidatedCount")?,
            payloads_made_unavailable: u32::try_from(u64_value(object, "payloadsMadeUnavailable")?)
                .context("purged payload count exceeds u32")?,
        },
        "reconciled" => MemoryResponse::Reconciled {
            pending_jobs: usize_value(object, "pendingJobs")?,
        },
        "outbox_jobs" => MemoryResponse::OutboxJobs {
            jobs: decode_locked_field::<Vec<MemoryOutboxJob>>(
                object,
                "jobs",
                validate_outbox_jobs_v1,
            )?,
        },
        "outbox_job_retried" => MemoryResponse::OutboxJobRetried {
            operation_id: operation_id(object, "operationId")?,
            job: decode_locked_field::<MemoryOutboxJob>(object, "job", validate_outbox_job_v1)?,
        },
        "outbox_job_discarded" => MemoryResponse::OutboxJobDiscarded {
            operation_id: operation_id(object, "operationId")?,
            job: decode_locked_field::<MemoryOutboxJob>(object, "job", validate_outbox_job_v1)?,
        },
        "proposals" => MemoryResponse::Proposals {
            queue: decode_queue(string_ref(object, "queue")?)?,
            entries: decode_locked_field::<Vec<ProposalQueueEntry>>(
                object,
                "entries",
                validate_proposal_entries_v1,
            )?,
        },
        "proposal_adjudicated" => MemoryResponse::ProposalAdjudicated {
            receipt: decode_locked_field::<ProposalAdjudicationReceipt>(
                object,
                "receipt",
                validate_proposal_adjudication_v1,
            )?,
        },
        "recall_feedback_recorded" => MemoryResponse::RecallFeedbackRecorded {
            feedback: decode_locked_field::<RecallFeedback>(
                object,
                "feedback",
                validate_recall_feedback_v1,
            )?,
        },
        "artifact_collection_created" => MemoryResponse::ArtifactCollectionCreated {
            receipt: decode_artifact_collection_receipt(required(object, "receipt")?)?,
        },
        "artifact_snapshot_imported" => MemoryResponse::ArtifactSnapshotImported {
            receipt: decode_artifact_snapshot_receipt(required(object, "receipt")?)?,
        },
        "artifact_passages_created" => MemoryResponse::ArtifactPassagesCreated {
            receipt: decode_artifact_passage_batch_receipt(required(object, "receipt")?)?,
        },
        "artifact_snapshot_materialized" | "evidence_source_resolved" => {
            anyhow::bail!("exact memory bytes require the dedicated streaming API")
        }
        "unsupported" => MemoryResponse::Unsupported {
            operation: string(object, "operation")?,
            reason: string(object, "reason")?,
        },
        _ => anyhow::bail!("unknown memory operator result type"),
    })
}

fn encode_artifact_collection_receipt(receipt: &ArtifactCollectionReceipt) -> Value {
    json!({
        "collection": record_ref_label(RecordRef::ArtifactCollection(receipt.id)),
        "availabilityRevision": receipt.availability_revision,
    })
}

fn decode_artifact_collection_receipt(value: &Value) -> anyhow::Result<ArtifactCollectionReceipt> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("artifact collection receipt must be an object"))?;
    Ok(ArtifactCollectionReceipt {
        id: collection_id(object, "collection")?,
        availability_revision: u64_value(object, "availabilityRevision")?,
    })
}

fn encode_evidence_receipt(receipt: &EvidenceReceipt) -> Value {
    json!({
        "evidence": record_ref_label(RecordRef::Evidence(receipt.id)),
        "availabilityRevision": receipt.availability_revision,
    })
}

fn decode_evidence_receipt(value: &Value) -> anyhow::Result<EvidenceReceipt> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("evidence receipt must be an object"))?;
    Ok(EvidenceReceipt {
        id: evidence_id(object, "evidence")?,
        availability_revision: u64_value(object, "availabilityRevision")?,
    })
}

fn encode_artifact_snapshot_receipt(receipt: &ArtifactSnapshotReceipt) -> Value {
    json!({
        "snapshot": record_ref_label(RecordRef::ArtifactSnapshot(receipt.id)),
        "availabilityRevision": receipt.availability_revision,
        "evidence": encode_evidence_receipt(&receipt.evidence),
    })
}

fn decode_artifact_snapshot_receipt(value: &Value) -> anyhow::Result<ArtifactSnapshotReceipt> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("artifact snapshot receipt must be an object"))?;
    Ok(ArtifactSnapshotReceipt {
        id: snapshot_id(object, "snapshot")?,
        availability_revision: u64_value(object, "availabilityRevision")?,
        evidence: decode_evidence_receipt(required(object, "evidence")?)?,
    })
}

fn encode_artifact_passage_batch_receipt(receipt: &ArtifactPassageBatchReceipt) -> Value {
    json!({
        "passages": receipt.passages.iter().map(|passage| json!({
            "passage": record_ref_label(RecordRef::ArtifactPassage(passage.id)),
            "availabilityRevision": passage.availability_revision,
            "evidence": encode_evidence_receipt(&passage.evidence),
        })).collect::<Vec<_>>(),
    })
}

fn decode_artifact_passage_batch_receipt(
    value: &Value,
) -> anyhow::Result<ArtifactPassageBatchReceipt> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("artifact passage batch receipt must be an object"))?;
    let passages = required(object, "passages")?
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("artifact passage receipts must be an array"))?
        .iter()
        .map(|value| {
            let passage = value
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("artifact passage receipt must be an object"))?;
            Ok(ArtifactPassageReceipt {
                id: passage_id(passage, "passage")?,
                availability_revision: u64_value(passage, "availabilityRevision")?,
                evidence: decode_evidence_receipt(required(passage, "evidence")?)?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(ArtifactPassageBatchReceipt { passages })
}

fn encode_locked<T: Serialize + ?Sized>(
    value: &T,
    validate: fn(&Value) -> anyhow::Result<()>,
) -> anyhow::Result<Value> {
    let encoded = serde_json::to_value(value).context("cannot encode locked v1 response field")?;
    validate(&encoded)?;
    Ok(encoded)
}

fn decode_locked_field<T: serde::de::DeserializeOwned>(
    object: &Map<String, Value>,
    key: &str,
    validate: fn(&Value) -> anyhow::Result<()>,
) -> anyhow::Result<T> {
    let value = required(object, key)?;
    validate(value)?;
    serde_json::from_value(value.clone())
        .with_context(|| format!("invalid memory operator result field `{key}`"))
}

fn validate_recall_batch_v1(value: &Value) -> anyhow::Result<()> {
    let batch = locked_object(value, "recall batch")?;
    ensure_exact_keys(
        batch,
        &["caseId", "caseRevision", "citations"],
        "recall batch",
    )?;
    for citation in locked_array(required(batch, "citations")?, "recall citations")? {
        let citation = locked_object(citation, "recall citation")?;
        ensure_exact_keys(
            citation,
            &[
                "record",
                "revision",
                "scope",
                "temporal",
                "evidenceIds",
                "evidence",
                "text",
                "exactMatch",
                "matchedTermCount",
            ],
            "recall citation",
        )?;
        ensure_exact_keys(
            locked_object(required(citation, "temporal")?, "recall temporal facts")?,
            &[
                "observed_at_ms",
                "source_at_ms",
                "valid_from_ms",
                "valid_to_ms",
            ],
            "recall temporal facts",
        )?;
        for evidence in locked_array(required(citation, "evidence")?, "recall evidence")? {
            validate_memory_evidence_citation_v1(evidence)?;
        }
    }
    Ok(())
}

fn validate_memory_evidence_citation_v1(value: &Value) -> anyhow::Result<()> {
    let evidence = locked_object(value, "recall evidence citation")?;
    ensure_exact_keys(
        evidence,
        &[
            "id",
            "revision",
            "class",
            "lifecycle",
            "artifact",
            "canonicalSource",
        ],
        "recall evidence citation",
    )?;
    validate_evidence_lifecycle_v1(required(evidence, "lifecycle")?)?;
    let artifact = required(evidence, "artifact")?;
    if !artifact.is_null() {
        validate_artifact_provenance_v1(artifact)?;
    }
    let source = required(evidence, "canonicalSource")?;
    if !source.is_null() {
        let source = locked_object(source, "canonical source pin")?;
        ensure_exact_keys(
            source,
            &[
                "sessionId",
                "runId",
                "observedStateRevision",
                "source",
                "contentDigest",
                "byteLen",
            ],
            "canonical source pin",
        )?;
        let source_kind = locked_object(required(source, "source")?, "canonical source kind")?;
        match string_ref(source_kind, "kind")? {
            "conversation_item" => ensure_exact_keys(
                source_kind,
                &["kind", "item_id", "item_revision"],
                "conversation item source",
            )?,
            "tool_call" => {
                ensure_exact_keys(source_kind, &["kind", "tool_call_id"], "tool call source")?
            }
            _ => anyhow::bail!("unknown canonical source kind in v1 response"),
        }
    }
    Ok(())
}

fn validate_evidence_lifecycle_v1(value: &Value) -> anyhow::Result<()> {
    if value.as_str() == Some("Direct") {
        return Ok(());
    }
    let lifecycle = locked_object(value, "evidence lifecycle")?;
    ensure_exact_keys(lifecycle, &["TerminalTurn"], "evidence lifecycle")?;
    ensure_exact_keys(
        locked_object(
            required(lifecycle, "TerminalTurn")?,
            "terminal-turn lifecycle",
        )?,
        &["source_event_digest", "status"],
        "terminal-turn lifecycle",
    )
}

fn validate_artifact_provenance_v1(value: &Value) -> anyhow::Result<()> {
    let provenance = locked_object(value, "artifact evidence provenance")?;
    anyhow::ensure!(
        provenance.len() == 1,
        "artifact evidence provenance must contain one v1 variant"
    );
    if let Some(snapshot) = provenance.get("Snapshot") {
        return ensure_exact_keys(
            locked_object(snapshot, "snapshot provenance")?,
            &["collection_id", "snapshot_id", "byte_len"],
            "snapshot provenance",
        );
    }
    if let Some(passage) = provenance.get("Passage") {
        let passage = locked_object(passage, "passage provenance")?;
        ensure_exact_keys(
            passage,
            &["collection_id", "snapshot_id", "passage_id", "locator"],
            "passage provenance",
        )?;
        return validate_artifact_locator_v1(required(passage, "locator")?);
    }
    anyhow::bail!("unknown artifact evidence provenance in v1 response")
}

fn validate_artifact_locator_v1(value: &Value) -> anyhow::Result<()> {
    let locator = locked_object(value, "artifact locator")?;
    ensure_exact_keys(
        locator,
        &["ordinal", "byte_range", "page_range", "time_range_ms"],
        "artifact locator",
    )?;
    for key in ["byte_range", "page_range", "time_range_ms"] {
        let range = required(locator, key)?;
        if !range.is_null() {
            ensure_exact_keys(
                locked_object(range, "artifact range")?,
                &["start", "end_exclusive"],
                "artifact range",
            )?;
        }
    }
    Ok(())
}

fn validate_inspected_record_v1(value: &Value) -> anyhow::Result<()> {
    let record = locked_object(value, "inspected record")?;
    anyhow::ensure!(
        record.len() == 1,
        "inspected record must contain one v1 variant"
    );
    let (variant, payload) = record
        .iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("inspected record has no variant"))?;
    let payload = locked_object(payload, "inspected record payload")?;
    match variant.as_str() {
        "Evidence" => {
            ensure_exact_keys(payload, &["header", "availability", "text"], variant)?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "class",
                    "captured_by",
                    "scope",
                    "temporal",
                    "lifecycle",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "evidence header",
            )?;
            validate_availability_v1(required(payload, "availability")?, "evidence_id")?;
        }
        "Claim" => {
            ensure_exact_keys(payload, &["header", "proposition"], variant)?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "revision",
                    "previous_revision",
                    "domain",
                    "scope",
                    "temporal",
                    "evidence_ids",
                    "state",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "claim header",
            )?;
        }
        "Entity" => {
            ensure_exact_keys(payload, &["header", "canonical_name", "aliases"], variant)?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "revision",
                    "previous_revision",
                    "kind",
                    "scope",
                    "temporal",
                    "evidence_ids",
                    "state",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "entity header",
            )?;
        }
        "SemanticRelation" => {
            ensure_exact_keys(
                payload,
                &["header", "qualifier", "payload_available"],
                variant,
            )?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "revision",
                    "previous_revision",
                    "from",
                    "to",
                    "kind",
                    "scope",
                    "evidence_ids",
                    "state",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "semantic relation header",
            )?;
        }
        "Proposal" => {
            ensure_exact_keys(payload, &["header", "source_evidence", "changes"], variant)?;
            validate_proposal_header_v1(required(payload, "header")?)?;
        }
        "ProposalReview" => validate_proposal_review_case_v1(payload)?,
        "ArtifactCollection" => {
            ensure_exact_keys(payload, &["header", "availability", "label"], variant)?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "scope",
                    "created_by",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "artifact collection header",
            )?;
            validate_availability_v1(required(payload, "availability")?, "id")?;
        }
        "ArtifactSnapshot" => {
            ensure_exact_keys(
                payload,
                &[
                    "header",
                    "availability",
                    "media_type",
                    "content_digest",
                    "payload_available",
                ],
                variant,
            )?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "collection_id",
                    "evidence_id",
                    "scope",
                    "temporal",
                    "byte_len",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "artifact snapshot header",
            )?;
            validate_availability_v1(required(payload, "availability")?, "id")?;
        }
        "ArtifactPassage" => {
            ensure_exact_keys(payload, &["header", "availability", "text"], variant)?;
            validate_header_v1(
                required(payload, "header")?,
                &[
                    "id",
                    "collection_id",
                    "snapshot_id",
                    "evidence_id",
                    "scope",
                    "temporal",
                    "locator",
                    "recorded_at_ms",
                    "operation_id",
                ],
                "artifact passage header",
            )?;
            validate_availability_v1(required(payload, "availability")?, "id")?;
        }
        _ => anyhow::bail!("unknown inspected record variant in v1 response"),
    }
    Ok(())
}

fn validate_header_v1(value: &Value, keys: &[&str], label: &str) -> anyhow::Result<()> {
    ensure_exact_keys(locked_object(value, label)?, keys, label)
}

fn validate_availability_v1(value: &Value, id_key: &str) -> anyhow::Result<()> {
    ensure_exact_keys(
        locked_object(value, "availability revision")?,
        &[
            id_key,
            "revision",
            "state",
            "recorded_at_ms",
            "operation_id",
        ],
        "availability revision",
    )
}

fn validate_outbox_jobs_v1(value: &Value) -> anyhow::Result<()> {
    for job in locked_array(value, "outbox jobs")? {
        validate_outbox_job_v1(job)?;
    }
    Ok(())
}

fn validate_outbox_job_v1(value: &Value) -> anyhow::Result<()> {
    ensure_exact_keys(
        locked_object(value, "outbox job")?,
        &[
            "jobId",
            "runId",
            "sessionId",
            "state",
            "outboxRevision",
            "boundaryAttempts",
            "pipelineAttempts",
            "nextAttemptAtMs",
            "deadLetterReason",
        ],
        "outbox job",
    )
}

fn validate_proposal_entries_v1(value: &Value) -> anyhow::Result<()> {
    for entry in locked_array(value, "proposal entries")? {
        validate_proposal_entry_v1(entry)?;
    }
    Ok(())
}

fn validate_proposal_entry_v1(value: &Value) -> anyhow::Result<()> {
    let entry = locked_object(value, "proposal entry")?;
    ensure_exact_keys(entry, &["proposal", "latestReview"], "proposal entry")?;
    validate_proposal_header_v1(required(entry, "proposal")?)?;
    let latest_review = required(entry, "latestReview")?;
    if !latest_review.is_null() {
        validate_proposal_review_case_v1(locked_object(latest_review, "proposal review case")?)?;
    }
    Ok(())
}

fn validate_proposal_header_v1(value: &Value) -> anyhow::Result<()> {
    validate_header_v1(
        value,
        &[
            "id",
            "revision",
            "previous_revision",
            "source_job_id",
            "scope",
            "status",
            "state",
            "recorded_at_ms",
            "operation_id",
        ],
        "proposal header",
    )
}

fn validate_proposal_review_case_v1(review: &Map<String, Value>) -> anyhow::Result<()> {
    ensure_exact_keys(review, &["header", "findings"], "proposal review case")?;
    validate_header_v1(
        required(review, "header")?,
        &[
            "id",
            "revision",
            "previous_revision",
            "proposal_id",
            "proposal_revision",
            "recall_case_id",
            "recall_case_revision",
            "verdict",
            "scope",
            "state",
            "recorded_at_ms",
            "operation_id",
        ],
        "proposal review header",
    )?;
    let findings = required(review, "findings")?;
    if !findings.is_null() {
        for finding in locked_array(findings, "proposal review findings")? {
            ensure_exact_keys(
                locked_object(finding, "proposal review finding")?,
                &["code", "change_index", "pins"],
                "proposal review finding",
            )?;
        }
    }
    Ok(())
}

fn validate_proposal_adjudication_v1(value: &Value) -> anyhow::Result<()> {
    let receipt = locked_object(value, "proposal adjudication receipt")?;
    ensure_exact_keys(
        receipt,
        &["proposal", "draft_mappings", "changed_records"],
        "proposal adjudication receipt",
    )?;
    ensure_exact_keys(
        locked_object(required(receipt, "proposal")?, "proposal receipt")?,
        &["id", "revision", "status"],
        "proposal receipt",
    )?;
    for mapping in locked_array(required(receipt, "draft_mappings")?, "draft mappings")? {
        ensure_exact_keys(
            locked_object(mapping, "draft mapping")?,
            &["draft_id", "record"],
            "draft mapping",
        )?;
    }
    for changed in locked_array(required(receipt, "changed_records")?, "changed records")? {
        ensure_exact_keys(
            locked_object(changed, "changed record")?,
            &["record", "revision", "state"],
            "changed record",
        )?;
    }
    Ok(())
}

fn validate_recall_feedback_v1(value: &Value) -> anyhow::Result<()> {
    let feedback = locked_object(value, "recall feedback")?;
    ensure_exact_keys(
        feedback,
        &[
            "id",
            "era_id",
            "operation_id",
            "actor",
            "recall_case_id",
            "recall_case_revision",
            "candidate",
            "kind",
            "recorded_at_ms",
        ],
        "recall feedback",
    )?;
    let candidate = required(feedback, "candidate")?;
    if !candidate.is_null() {
        ensure_exact_keys(
            locked_object(candidate, "recall feedback candidate")?,
            &["record", "revision"],
            "recall feedback candidate",
        )?;
    }
    Ok(())
}

fn locked_object<'a>(value: &'a Value, label: &str) -> anyhow::Result<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("{label} must be an object in v1 response"))
}

fn locked_array<'a>(value: &'a Value, label: &str) -> anyhow::Result<&'a [Value]> {
    value
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| anyhow::anyhow!("{label} must be an array in v1 response"))
}

fn ensure_exact_keys(
    object: &Map<String, Value>,
    expected: &[&str],
    label: &str,
) -> anyhow::Result<()> {
    let missing = expected
        .iter()
        .copied()
        .filter(|key| !object.contains_key(*key))
        .collect::<Vec<_>>();
    let unexpected = object
        .keys()
        .filter(|key| !expected.contains(&key.as_str()))
        .map(String::as_str)
        .collect::<Vec<_>>();
    anyhow::ensure!(
        missing.is_empty() && unexpected.is_empty(),
        "{label} changed its locked v1 schema (missing: {missing:?}; unexpected: {unexpected:?}); add an explicit adapter and API version bump",
    );
    Ok(())
}

fn validate_envelope(api_version: &str, request_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        api_version == MEMORY_OPERATOR_API_VERSION,
        "unsupported memory operator API version"
    );
    validate_request_id(request_id)
}

pub fn validate_request_id(request_id: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !request_id.is_empty()
            && request_id.len() <= 128
            && request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "invalid memory operator request id"
    );
    Ok(())
}

fn encode_command(command: &OperatorMemoryCommand) -> anyhow::Result<(&'static str, Value)> {
    Ok(match command {
        OperatorMemoryCommand::Recall { query, limit } => {
            ("recall", json!({"query": query, "limit": limit}))
        }
        OperatorMemoryCommand::RememberUserClaim {
            operation_id,
            domain,
            evidence_text,
            proposition,
            observed_at_ms,
        } => (
            "remember_user_claim",
            json!({
                "operationId": operation_id.to_string(),
                "domain": encode_domain(*domain),
                "evidenceText": evidence_text,
                "proposition": proposition,
                "observedAtMs": observed_at_ms,
            }),
        ),
        OperatorMemoryCommand::Inspect { record, revision } => (
            "inspect",
            json!({"record": record_ref_label(*record), "revision": revision}),
        ),
        OperatorMemoryCommand::CorrectUserClaim {
            operation_id,
            claim_id,
            expected_revision,
            evidence_text,
            replacement_proposition,
            observed_at_ms,
        } => (
            "correct_user_claim",
            json!({
                "operationId": operation_id.to_string(),
                "claim": record_ref_label(RecordRef::Claim(*claim_id)),
                "expectedRevision": expected_revision,
                "evidenceText": evidence_text,
                "replacementProposition": replacement_proposition,
                "observedAtMs": observed_at_ms,
            }),
        ),
        OperatorMemoryCommand::Retract {
            record,
            expected_revision,
        } => (
            "retract",
            json!({"record": record_ref_label(*record), "expectedRevision": expected_revision}),
        ),
        OperatorMemoryCommand::PreviewPurge { selector } => (
            "preview_purge",
            json!({"selector": encode_purge_selector(selector)}),
        ),
        OperatorMemoryCommand::ConfirmPurge { preview_token } => {
            ("confirm_purge", json!({"previewToken": preview_token}))
        }
        OperatorMemoryCommand::ListUnresolvedJobs { limit } => {
            ("list_unresolved_jobs", json!({"limit": limit}))
        }
        OperatorMemoryCommand::ListDeadLetterJobs { limit } => {
            ("list_dead_letter_jobs", json!({"limit": limit}))
        }
        OperatorMemoryCommand::RetryDeadLetterJob {
            operation_id,
            run_id,
            expected_revision,
        } => (
            "retry_dead_letter_job",
            json!({
                "operationId": operation_id.to_string(),
                "runId": run_id,
                "expectedRevision": expected_revision,
            }),
        ),
        OperatorMemoryCommand::DiscardDeadLetterJob {
            operation_id,
            run_id,
            expected_revision,
        } => (
            "discard_dead_letter_job",
            json!({
                "operationId": operation_id.to_string(),
                "runId": run_id,
                "expectedRevision": expected_revision,
            }),
        ),
        OperatorMemoryCommand::ListProposals { queue, limit } => (
            "list_proposals",
            json!({"queue": encode_queue(*queue), "limit": limit}),
        ),
        OperatorMemoryCommand::AdjudicateProposal {
            operation_id,
            proposal_id,
            expected_proposal_revision,
            review_case_id,
            expected_review_revision,
            decision,
        } => (
            "adjudicate_proposal",
            json!({
                "operationId": operation_id.to_string(),
                "proposal": record_ref_label(RecordRef::Proposal(*proposal_id)),
                "expectedProposalRevision": expected_proposal_revision,
                "review": record_ref_label(RecordRef::ProposalReview(*review_case_id)),
                "expectedReviewRevision": expected_review_revision,
                "decision": match decision { ProposalDecision::Accept => "accept", ProposalDecision::Reject => "reject" },
            }),
        ),
        OperatorMemoryCommand::RecordRecallFeedback {
            operation_id,
            recall_case_id,
            recall_case_revision,
            candidate,
            kind,
        } => (
            "record_recall_feedback",
            json!({
                "operationId": operation_id.to_string(),
                "recallCaseId": recall_case_id.to_string(),
                "recallCaseRevision": recall_case_revision,
                "candidate": candidate.map(|pin| json!({
                    "record": record_ref_label(pin.record),
                    "revision": pin.revision,
                })),
                "feedback": encode_feedback(*kind),
            }),
        ),
        OperatorMemoryCommand::CreateArtifactCollection {
            operation_id,
            label,
        } => (
            "create_artifact_collection",
            json!({"operationId": operation_id.to_string(), "label": label}),
        ),
        OperatorMemoryCommand::RecallArtifactCollection {
            query,
            collection_id,
            limit,
        } => (
            "recall_artifact_collection",
            json!({
                "query": query,
                "collection": record_ref_label(RecordRef::ArtifactCollection(*collection_id)),
                "limit": limit,
            }),
        ),
        OperatorMemoryCommand::CreateArtifactPassages {
            operation_id,
            snapshot_id,
            expected_snapshot_revision,
            passages,
        } => (
            "create_artifact_passages",
            json!({
                "operationId": operation_id.to_string(),
                "snapshot": record_ref_label(RecordRef::ArtifactSnapshot(*snapshot_id)),
                "expectedSnapshotRevision": expected_snapshot_revision,
                "passages": passages.iter().map(encode_passage).collect::<Vec<_>>(),
            }),
        ),
        OperatorMemoryCommand::ImportArtifactSnapshot { .. }
        | OperatorMemoryCommand::MaterializeArtifactSnapshot { .. }
        | OperatorMemoryCommand::ResolveEvidenceSource { .. } => {
            anyhow::bail!("exact memory bytes require the dedicated streaming API")
        }
    })
}

fn decode_command(operation: &str, arguments: Value) -> anyhow::Result<OperatorMemoryCommand> {
    let object = arguments
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("memory operator arguments must be an object"))?;
    Ok(match operation {
        "recall" => OperatorMemoryCommand::Recall {
            query: string(object, "query")?,
            limit: usize_value(object, "limit")?,
        },
        "remember_user_claim" => OperatorMemoryCommand::RememberUserClaim {
            operation_id: operation_id(object, "operationId")?,
            domain: decode_domain(string_ref(object, "domain")?)?,
            evidence_text: string(object, "evidenceText")?,
            proposition: string(object, "proposition")?,
            observed_at_ms: i64_value(object, "observedAtMs")?,
        },
        "inspect" => OperatorMemoryCommand::Inspect {
            record: record(object, "record")?,
            revision: optional_u64(object, "revision")?,
        },
        "correct_user_claim" => OperatorMemoryCommand::CorrectUserClaim {
            operation_id: operation_id(object, "operationId")?,
            claim_id: claim_id(object, "claim")?,
            expected_revision: u64_value(object, "expectedRevision")?,
            evidence_text: string(object, "evidenceText")?,
            replacement_proposition: string(object, "replacementProposition")?,
            observed_at_ms: i64_value(object, "observedAtMs")?,
        },
        "retract" => OperatorMemoryCommand::Retract {
            record: record(object, "record")?,
            expected_revision: u64_value(object, "expectedRevision")?,
        },
        "preview_purge" => OperatorMemoryCommand::PreviewPurge {
            selector: decode_purge_selector(required(object, "selector")?)?,
        },
        "confirm_purge" => OperatorMemoryCommand::ConfirmPurge {
            preview_token: string(object, "previewToken")?,
        },
        "list_unresolved_jobs" => OperatorMemoryCommand::ListUnresolvedJobs {
            limit: usize_value(object, "limit")?,
        },
        "list_dead_letter_jobs" => OperatorMemoryCommand::ListDeadLetterJobs {
            limit: usize_value(object, "limit")?,
        },
        "retry_dead_letter_job" => OperatorMemoryCommand::RetryDeadLetterJob {
            operation_id: operation_id(object, "operationId")?,
            run_id: string(object, "runId")?,
            expected_revision: u64_value(object, "expectedRevision")?,
        },
        "discard_dead_letter_job" => OperatorMemoryCommand::DiscardDeadLetterJob {
            operation_id: operation_id(object, "operationId")?,
            run_id: string(object, "runId")?,
            expected_revision: u64_value(object, "expectedRevision")?,
        },
        "list_proposals" => OperatorMemoryCommand::ListProposals {
            queue: decode_queue(string_ref(object, "queue")?)?,
            limit: usize_value(object, "limit")?,
        },
        "adjudicate_proposal" => OperatorMemoryCommand::AdjudicateProposal {
            operation_id: operation_id(object, "operationId")?,
            proposal_id: proposal_id(object, "proposal")?,
            expected_proposal_revision: u64_value(object, "expectedProposalRevision")?,
            review_case_id: review_id(object, "review")?,
            expected_review_revision: u64_value(object, "expectedReviewRevision")?,
            decision: match string_ref(object, "decision")? {
                "accept" => ProposalDecision::Accept,
                "reject" => ProposalDecision::Reject,
                _ => anyhow::bail!("invalid proposal decision"),
            },
        },
        "record_recall_feedback" => OperatorMemoryCommand::RecordRecallFeedback {
            operation_id: operation_id(object, "operationId")?,
            recall_case_id: RecallCaseId(parse_ulid(string_ref(object, "recallCaseId")?)?),
            recall_case_revision: u64_value(object, "recallCaseRevision")?,
            candidate: object
                .get("candidate")
                .filter(|value| !value.is_null())
                .map(decode_record_pin)
                .transpose()?,
            kind: decode_feedback(string_ref(object, "feedback")?)?,
        },
        "create_artifact_collection" => OperatorMemoryCommand::CreateArtifactCollection {
            operation_id: operation_id(object, "operationId")?,
            label: string(object, "label")?,
        },
        "recall_artifact_collection" => OperatorMemoryCommand::RecallArtifactCollection {
            query: string(object, "query")?,
            collection_id: collection_id(object, "collection")?,
            limit: usize_value(object, "limit")?,
        },
        "create_artifact_passages" => OperatorMemoryCommand::CreateArtifactPassages {
            operation_id: operation_id(object, "operationId")?,
            snapshot_id: snapshot_id(object, "snapshot")?,
            expected_snapshot_revision: u64_value(object, "expectedSnapshotRevision")?,
            passages: required(object, "passages")?
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("passages must be an array"))?
                .iter()
                .map(decode_passage)
                .collect::<anyhow::Result<Vec<_>>>()?,
        },
        "import_artifact_snapshot"
        | "materialize_artifact_snapshot"
        | "resolve_evidence_source" => {
            anyhow::bail!("exact memory bytes require the dedicated streaming API")
        }
        _ => anyhow::bail!("unknown memory operator operation"),
    })
}

fn encode_domain(domain: UserClaimDomain) -> &'static str {
    match domain {
        UserClaimDomain::Profile => "profile",
        UserClaimDomain::Preference => "preference",
        UserClaimDomain::Note => "note",
    }
}

fn decode_domain(value: &str) -> anyhow::Result<UserClaimDomain> {
    match value {
        "profile" => Ok(UserClaimDomain::Profile),
        "preference" => Ok(UserClaimDomain::Preference),
        "note" => Ok(UserClaimDomain::Note),
        _ => anyhow::bail!("invalid user claim domain"),
    }
}

fn encode_queue(queue: ProposalQueue) -> &'static str {
    match queue {
        ProposalQueue::All => "all",
        ProposalQueue::PendingReview => "pending_review",
        ProposalQueue::AwaitingAdjudication => "awaiting_adjudication",
    }
}

fn decode_queue(value: &str) -> anyhow::Result<ProposalQueue> {
    match value {
        "all" => Ok(ProposalQueue::All),
        "pending_review" => Ok(ProposalQueue::PendingReview),
        "awaiting_adjudication" => Ok(ProposalQueue::AwaitingAdjudication),
        _ => anyhow::bail!("invalid proposal queue"),
    }
}

fn encode_feedback(kind: RecallFeedbackKind) -> &'static str {
    match kind {
        RecallFeedbackKind::Relevant => "relevant",
        RecallFeedbackKind::Irrelevant => "irrelevant",
        RecallFeedbackKind::Outdated => "outdated",
        RecallFeedbackKind::Unsafe => "unsafe",
        RecallFeedbackKind::MissingExpectedRecord => "missing_expected_record",
    }
}

fn decode_feedback(value: &str) -> anyhow::Result<RecallFeedbackKind> {
    match value {
        "relevant" => Ok(RecallFeedbackKind::Relevant),
        "irrelevant" => Ok(RecallFeedbackKind::Irrelevant),
        "outdated" => Ok(RecallFeedbackKind::Outdated),
        "unsafe" => Ok(RecallFeedbackKind::Unsafe),
        "missing_expected_record" => Ok(RecallFeedbackKind::MissingExpectedRecord),
        _ => anyhow::bail!("invalid recall feedback kind"),
    }
}

fn encode_purge_selector(selector: &PurgeSelector) -> Value {
    match selector {
        PurgeSelector::Record { record } => {
            json!({"kind": "record", "record": record_ref_label(*record)})
        }
        PurgeSelector::Session { session_id } => {
            json!({"kind": "session", "sessionId": session_id})
        }
        PurgeSelector::Task { task_id } => json!({"kind": "task", "taskId": task_id}),
        PurgeSelector::Subject { subject_id } => {
            json!({"kind": "subject", "subjectId": subject_id})
        }
        PurgeSelector::ArtifactSnapshot { snapshot_id } => {
            json!({"kind": "artifact_snapshot", "snapshotId": snapshot_id})
        }
        PurgeSelector::ArtifactCollection { collection_id } => {
            json!({"kind": "artifact_collection", "collectionId": collection_id})
        }
        PurgeSelector::Domain { domain } => {
            json!({"kind": "domain", "domain": format!("{domain:?}")})
        }
        PurgeSelector::ObservedRange {
            from_ms,
            through_ms,
        } => json!({"kind": "observed_range", "fromMs": from_ms, "throughMs": through_ms}),
        PurgeSelector::AllMemory => json!({"kind": "all_memory"}),
    }
}

fn decode_purge_selector(value: &Value) -> anyhow::Result<PurgeSelector> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("purge selector must be an object"))?;
    match string_ref(object, "kind")? {
        "record" => Ok(PurgeSelector::Record {
            record: record(object, "record")?,
        }),
        "session" => Ok(PurgeSelector::Session {
            session_id: string(object, "sessionId")?,
        }),
        "task" => Ok(PurgeSelector::Task {
            task_id: string(object, "taskId")?,
        }),
        "subject" => Ok(PurgeSelector::Subject {
            subject_id: string(object, "subjectId")?,
        }),
        "artifact_snapshot" => Ok(PurgeSelector::ArtifactSnapshot {
            snapshot_id: string(object, "snapshotId")?,
        }),
        "artifact_collection" => Ok(PurgeSelector::ArtifactCollection {
            collection_id: string(object, "collectionId")?,
        }),
        "observed_range" => Ok(PurgeSelector::ObservedRange {
            from_ms: i64_value(object, "fromMs")?,
            through_ms: i64_value(object, "throughMs")?,
        }),
        "all_memory" => Ok(PurgeSelector::AllMemory),
        // Domain is deliberately not accepted until a stable wire vocabulary
        // is defined for every MemoryDomain variant.
        "domain" => anyhow::bail!("domain purge is not available in memory API v1"),
        _ => anyhow::bail!("invalid purge selector"),
    }
}

fn encode_passage(passage: &NewArtifactPassage) -> Value {
    json!({
        "locator": {
            "ordinal": passage.locator.ordinal,
            "byteRange": passage.locator.byte_range.map(encode_range),
            "pageRange": passage.locator.page_range.map(encode_range),
            "timeRangeMs": passage.locator.time_range_ms.map(encode_range),
        },
        "text": passage.text,
    })
}

fn decode_passage(value: &Value) -> anyhow::Result<NewArtifactPassage> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("artifact passage must be an object"))?;
    let locator = required(object, "locator")?
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("artifact passage locator must be an object"))?;
    Ok(NewArtifactPassage {
        locator: ArtifactLocator {
            ordinal: u32::try_from(u64_value(locator, "ordinal")?)
                .context("artifact passage ordinal exceeds u32")?,
            byte_range: optional_range(locator, "byteRange")?,
            page_range: optional_range(locator, "pageRange")?,
            time_range_ms: optional_range(locator, "timeRangeMs")?,
        },
        text: string(object, "text")?,
    })
}

fn encode_range(range: ArtifactRange) -> Value {
    json!({"start": range.start, "endExclusive": range.end_exclusive})
}

fn optional_range(object: &Map<String, Value>, key: &str) -> anyhow::Result<Option<ArtifactRange>> {
    object
        .get(key)
        .filter(|value| !value.is_null())
        .map(|value| {
            let range = value
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("{key} must be an object"))?;
            Ok(ArtifactRange {
                start: u64_value(range, "start")?,
                end_exclusive: u64_value(range, "endExclusive")?,
            })
        })
        .transpose()
}

fn decode_record_pin(value: &Value) -> anyhow::Result<RecordRevisionPin> {
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("candidate must be an object"))?;
    Ok(RecordRevisionPin {
        record: record(object, "record")?,
        revision: u64_value(object, "revision")?,
    })
}

fn required<'a>(object: &'a Map<String, Value>, key: &str) -> anyhow::Result<&'a Value> {
    object
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("missing memory operator argument `{key}`"))
}

fn string_ref<'a>(object: &'a Map<String, Value>, key: &str) -> anyhow::Result<&'a str> {
    required(object, key)?
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("memory operator argument `{key}` must be a string"))
}

fn string(object: &Map<String, Value>, key: &str) -> anyhow::Result<String> {
    string_ref(object, key).map(str::to_owned)
}

fn u64_value(object: &Map<String, Value>, key: &str) -> anyhow::Result<u64> {
    required(object, key)?.as_u64().ok_or_else(|| {
        anyhow::anyhow!("memory operator argument `{key}` must be an unsigned integer")
    })
}

fn usize_value(object: &Map<String, Value>, key: &str) -> anyhow::Result<usize> {
    usize::try_from(u64_value(object, key)?).context("memory operator limit exceeds usize")
}

fn i64_value(object: &Map<String, Value>, key: &str) -> anyhow::Result<i64> {
    required(object, key)?
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("memory operator argument `{key}` must be an integer"))
}

fn optional_u64(object: &Map<String, Value>, key: &str) -> anyhow::Result<Option<u64>> {
    object
        .get(key)
        .filter(|value| !value.is_null())
        .map(|value| {
            value.as_u64().ok_or_else(|| {
                anyhow::anyhow!("memory operator argument `{key}` must be an unsigned integer")
            })
        })
        .transpose()
}

fn parse_ulid(value: &str) -> anyhow::Result<ulid::Ulid> {
    value.parse().context("invalid memory operator ULID")
}

fn operation_id(object: &Map<String, Value>, key: &str) -> anyhow::Result<OperationId> {
    Ok(OperationId(parse_ulid(string_ref(object, key)?)?))
}

fn record(object: &Map<String, Value>, key: &str) -> anyhow::Result<RecordRef> {
    parse_record_ref(string_ref(object, key)?)
}

macro_rules! typed_record_id {
    ($name:ident, $variant:ident, $ty:ty) => {
        fn $name(object: &Map<String, Value>, key: &str) -> anyhow::Result<$ty> {
            match record(object, key)? {
                RecordRef::$variant(id) => Ok(id),
                _ => anyhow::bail!("memory operator argument has the wrong record type"),
            }
        }
    };
}

typed_record_id!(claim_id, Claim, ClaimId);
typed_record_id!(evidence_id, Evidence, EvidenceId);
typed_record_id!(proposal_id, Proposal, ProposalId);
typed_record_id!(review_id, ProposalReview, ProposalReviewCaseId);
typed_record_id!(relation_id, SemanticRelation, RelationId);
typed_record_id!(collection_id, ArtifactCollection, ArtifactCollectionId);
typed_record_id!(snapshot_id, ArtifactSnapshot, ArtifactSnapshotId);
typed_record_id!(passage_id, ArtifactPassage, ArtifactPassageId);

#[cfg(test)]
mod tests {
    use super::*;

    fn object_with_keys(keys: &[&str]) -> Value {
        Value::Object(
            keys.iter()
                .map(|key| ((*key).to_string(), Value::Null))
                .collect(),
        )
    }

    fn assert_exact_golden_keys(value: &Value, expected: &[&str]) {
        let mut actual = value
            .as_object()
            .expect("golden schema must be an object")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        actual.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn capability_is_stable_private_and_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory-operator.capability");
        assert!(read_capability(&path).is_err());
        assert!(!path.exists(), "a read-only client must not mint authority");
        let first = load_or_create_capability(&path).unwrap();
        let second = load_or_create_capability(&path).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let symlink = temp.path().join("symlink.capability");
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(read_capability(&symlink).is_err());
    }

    #[test]
    fn versioned_request_round_trips_without_application_enum_tag() {
        let operation_id = OperationId::new();
        let request =
            MemoryOperatorRequestV1::from_application(&OperatorMemoryCommand::RememberUserClaim {
                operation_id,
                domain: UserClaimDomain::Preference,
                evidence_text: "I prefer oolong".to_string(),
                proposition: "The owner prefers oolong".to_string(),
                observed_at_ms: 1_700_000_000_000,
            })
            .unwrap();
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["apiVersion"], MEMORY_OPERATOR_API_VERSION);
        assert_eq!(encoded["operation"], "remember_user_claim");
        assert!(encoded.get("command").is_none());
        assert_eq!(
            encoded["arguments"]["operationId"],
            operation_id.to_string()
        );

        let (_, decoded) = request.into_application().unwrap();
        assert!(matches!(
            decoded,
            OperatorMemoryCommand::RememberUserClaim { operation_id: decoded, .. }
                if decoded == operation_id
        ));
    }

    #[test]
    fn bulk_bytes_are_rejected_by_the_generic_json_protocol() {
        let error = MemoryOperatorRequestV1::from_application(
            &OperatorMemoryCommand::ImportArtifactSnapshot {
                operation_id: OperationId::new(),
                collection_id: ArtifactCollectionId::new(),
                expected_collection_revision: 1,
                observed_at_ms: 1,
                media_type: "application/octet-stream".to_string(),
                bytes: vec![1, 2, 3],
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("dedicated streaming API"));
    }

    #[test]
    fn response_envelope_pins_version_and_request_id() {
        let response = MemoryResponse::Retraction {
            record: RecordRef::Evidence(EvidenceId::new()),
            revision: 2,
        };
        let wire = MemoryOperatorResponseV1::success("request-1".to_string(), &response).unwrap();
        assert_eq!(wire.api_version, MEMORY_OPERATOR_API_VERSION);
        assert_eq!(wire.request_id, "request-1");
        assert_eq!(wire.result_type.as_deref(), Some("retraction"));
        assert!(matches!(
            wire.into_application().unwrap(),
            MemoryResponse::Retraction { revision: 2, .. }
        ));
    }

    #[test]
    fn artifact_snapshot_response_has_a_frozen_nested_v1_shape() {
        let snapshot_id = ArtifactSnapshotId::new();
        let evidence_id = EvidenceId::new();
        let response = MemoryResponse::ArtifactSnapshotImported {
            receipt: ArtifactSnapshotReceipt {
                id: snapshot_id,
                availability_revision: 4,
                evidence: EvidenceReceipt {
                    id: evidence_id,
                    availability_revision: 2,
                },
            },
        };

        let wire = MemoryOperatorResponseV1::success("request-2".to_string(), &response).unwrap();

        assert_eq!(
            wire.result_type.as_deref(),
            Some("artifact_snapshot_imported")
        );
        assert_eq!(
            wire.result.as_ref(),
            Some(&json!({
                "receipt": {
                    "snapshot": format!("artifact-snapshot:{snapshot_id}"),
                    "availabilityRevision": 4,
                    "evidence": {
                        "evidence": format!("evidence:{evidence_id}"),
                        "availabilityRevision": 2,
                    }
                }
            }))
        );
        assert!(matches!(
            wire.into_application().unwrap(),
            MemoryResponse::ArtifactSnapshotImported { receipt }
                if receipt.id == snapshot_id && receipt.evidence.id == evidence_id
        ));
    }

    #[test]
    fn serde_backed_v1_results_lock_golden_keys_and_reject_unknown_keys() {
        let recall_citation = json!({
            "record": null,
            "revision": null,
            "scope": null,
            "temporal": {
                "observed_at_ms": null,
                "source_at_ms": null,
                "valid_from_ms": null,
                "valid_to_ms": null,
            },
            "evidenceIds": [],
            "evidence": [{
                "id": null,
                "revision": null,
                "class": null,
                "lifecycle": "Direct",
                "artifact": null,
                "canonicalSource": null,
            }],
            "text": null,
            "exactMatch": null,
            "matchedTermCount": null,
        });
        let recall = json!({
            "caseId": null,
            "caseRevision": null,
            "citations": [recall_citation.clone()],
        });
        let outbox_job = object_with_keys(&[
            "jobId",
            "runId",
            "sessionId",
            "state",
            "outboxRevision",
            "boundaryAttempts",
            "pipelineAttempts",
            "nextAttemptAtMs",
            "deadLetterReason",
        ]);
        let proposal_entry = json!({
            "proposal": object_with_keys(&[
                "id",
                "revision",
                "previous_revision",
                "source_job_id",
                "scope",
                "status",
                "state",
                "recorded_at_ms",
                "operation_id",
            ]),
            "latestReview": null,
        });
        let adjudication = json!({
            "proposal": object_with_keys(&["id", "revision", "status"]),
            "draft_mappings": [],
            "changed_records": [],
        });
        let feedback = json!({
            "id": null,
            "era_id": null,
            "operation_id": null,
            "actor": null,
            "recall_case_id": null,
            "recall_case_revision": null,
            "candidate": null,
            "kind": null,
            "recorded_at_ms": null,
        });

        type Validator = fn(&Value) -> anyhow::Result<()>;
        let cases: Vec<(&str, Value, Validator, &[&str])> = vec![
            (
                "recall",
                recall.clone(),
                validate_recall_batch_v1,
                &["caseId", "caseRevision", "citations"],
            ),
            (
                "outbox job",
                outbox_job.clone(),
                validate_outbox_job_v1,
                &[
                    "jobId",
                    "runId",
                    "sessionId",
                    "state",
                    "outboxRevision",
                    "boundaryAttempts",
                    "pipelineAttempts",
                    "nextAttemptAtMs",
                    "deadLetterReason",
                ],
            ),
            (
                "proposal entry",
                proposal_entry.clone(),
                validate_proposal_entry_v1,
                &["proposal", "latestReview"],
            ),
            (
                "proposal adjudication",
                adjudication,
                validate_proposal_adjudication_v1,
                &["proposal", "draft_mappings", "changed_records"],
            ),
            (
                "recall feedback",
                feedback,
                validate_recall_feedback_v1,
                &[
                    "id",
                    "era_id",
                    "operation_id",
                    "actor",
                    "recall_case_id",
                    "recall_case_revision",
                    "candidate",
                    "kind",
                    "recorded_at_ms",
                ],
            ),
        ];

        for (label, golden, validate, keys) in cases {
            assert_exact_golden_keys(&golden, keys);
            validate(&golden).unwrap_or_else(|error| panic!("{label}: {error:#}"));

            let mut drifted = golden;
            drifted
                .as_object_mut()
                .unwrap()
                .insert("unexpectedV1Drift".to_string(), Value::Bool(true));
            let error = validate(&drifted).unwrap_err();
            assert!(
                error.to_string().contains("version bump"),
                "{label}: {error:#}"
            );
        }

        assert_exact_golden_keys(
            &recall_citation,
            &[
                "record",
                "revision",
                "scope",
                "temporal",
                "evidenceIds",
                "evidence",
                "text",
                "exactMatch",
                "matchedTermCount",
            ],
        );
        let mut nested_recall_drift = recall;
        nested_recall_drift["citations"][0]
            .as_object_mut()
            .unwrap()
            .insert("unexpectedV1Drift".to_string(), Value::Bool(true));
        assert!(validate_recall_batch_v1(&nested_recall_drift).is_err());

        validate_outbox_jobs_v1(&json!([outbox_job])).unwrap();
        validate_proposal_entries_v1(&json!([proposal_entry])).unwrap();
    }

    #[test]
    fn every_inspected_record_variant_locks_its_v1_payload_keys() {
        let evidence = json!({
            "Evidence": {
                "header": object_with_keys(&[
                    "id", "class", "captured_by", "scope", "temporal", "lifecycle",
                    "recorded_at_ms", "operation_id",
                ]),
                "availability": object_with_keys(&[
                    "evidence_id", "revision", "state", "recorded_at_ms", "operation_id",
                ]),
                "text": null,
            }
        });
        let claim = json!({
            "Claim": {
                "header": object_with_keys(&[
                    "id", "revision", "previous_revision", "domain", "scope", "temporal",
                    "evidence_ids", "state", "recorded_at_ms", "operation_id",
                ]),
                "proposition": null,
            }
        });
        let entity = json!({
            "Entity": {
                "header": object_with_keys(&[
                    "id", "revision", "previous_revision", "kind", "scope", "temporal",
                    "evidence_ids", "state", "recorded_at_ms", "operation_id",
                ]),
                "canonical_name": null,
                "aliases": null,
            }
        });
        let relation = json!({
            "SemanticRelation": {
                "header": object_with_keys(&[
                    "id", "revision", "previous_revision", "from", "to", "kind", "scope",
                    "evidence_ids", "state", "recorded_at_ms", "operation_id",
                ]),
                "qualifier": null,
                "payload_available": null,
            }
        });
        let proposal = json!({
            "Proposal": {
                "header": object_with_keys(&[
                    "id", "revision", "previous_revision", "source_job_id", "scope", "status",
                    "state", "recorded_at_ms", "operation_id",
                ]),
                "source_evidence": null,
                "changes": null,
            }
        });
        let proposal_review = json!({
            "ProposalReview": {
                "header": object_with_keys(&[
                    "id", "revision", "previous_revision", "proposal_id", "proposal_revision",
                    "recall_case_id", "recall_case_revision", "verdict", "scope", "state",
                    "recorded_at_ms", "operation_id",
                ]),
                "findings": null,
            }
        });
        let collection = json!({
            "ArtifactCollection": {
                "header": object_with_keys(&[
                    "id", "scope", "created_by", "recorded_at_ms", "operation_id",
                ]),
                "availability": object_with_keys(&[
                    "id", "revision", "state", "recorded_at_ms", "operation_id",
                ]),
                "label": null,
            }
        });
        let snapshot = json!({
            "ArtifactSnapshot": {
                "header": object_with_keys(&[
                    "id", "collection_id", "evidence_id", "scope", "temporal", "byte_len",
                    "recorded_at_ms", "operation_id",
                ]),
                "availability": object_with_keys(&[
                    "id", "revision", "state", "recorded_at_ms", "operation_id",
                ]),
                "media_type": null,
                "content_digest": null,
                "payload_available": null,
            }
        });
        let passage = json!({
            "ArtifactPassage": {
                "header": object_with_keys(&[
                    "id", "collection_id", "snapshot_id", "evidence_id", "scope", "temporal",
                    "locator", "recorded_at_ms", "operation_id",
                ]),
                "availability": object_with_keys(&[
                    "id", "revision", "state", "recorded_at_ms", "operation_id",
                ]),
                "text": null,
            }
        });

        let variants: Vec<(&str, Value, &[&str])> = vec![
            ("Evidence", evidence, &["header", "availability", "text"]),
            ("Claim", claim, &["header", "proposition"]),
            ("Entity", entity, &["header", "canonical_name", "aliases"]),
            (
                "SemanticRelation",
                relation,
                &["header", "qualifier", "payload_available"],
            ),
            (
                "Proposal",
                proposal,
                &["header", "source_evidence", "changes"],
            ),
            ("ProposalReview", proposal_review, &["header", "findings"]),
            (
                "ArtifactCollection",
                collection,
                &["header", "availability", "label"],
            ),
            (
                "ArtifactSnapshot",
                snapshot,
                &[
                    "header",
                    "availability",
                    "media_type",
                    "content_digest",
                    "payload_available",
                ],
            ),
            (
                "ArtifactPassage",
                passage,
                &["header", "availability", "text"],
            ),
        ];

        for (variant, golden, payload_keys) in variants {
            assert_exact_golden_keys(&golden, &[variant]);
            assert_exact_golden_keys(&golden[variant], payload_keys);
            validate_inspected_record_v1(&golden)
                .unwrap_or_else(|error| panic!("{variant}: {error:#}"));

            let mut drifted = golden;
            drifted[variant]
                .as_object_mut()
                .unwrap()
                .insert("unexpected_v1_drift".to_string(), Value::Bool(true));
            let error = validate_inspected_record_v1(&drifted).unwrap_err();
            assert!(
                error.to_string().contains("version bump"),
                "{variant}: {error:#}"
            );
        }
    }

    #[test]
    fn binary_response_variants_cannot_enter_the_json_envelope() {
        use crate::memory::system::{CanonicalRuntimeSourceKind, CanonicalRuntimeSourcePin};

        let materialized = MemoryResponse::ArtifactSnapshotMaterialized { blob: None };
        assert!(
            MemoryOperatorResponseV1::success("request-3".to_string(), &materialized)
                .unwrap_err()
                .to_string()
                .contains("dedicated streaming API")
        );

        let source = MemoryResponse::EvidenceSourceResolved {
            pin: CanonicalRuntimeSourcePin {
                session_id: "session-1".to_string(),
                run_id: "run-1".to_string(),
                observed_state_revision: 1,
                source: CanonicalRuntimeSourceKind::ConversationItem {
                    item_id: "item-1".to_string(),
                    item_revision: 1,
                },
                content_digest: *blake3::hash(b"exact").as_bytes(),
                byte_len: 5,
            },
            bytes: b"exact".to_vec(),
        };
        assert!(
            MemoryOperatorResponseV1::success("request-4".to_string(), &source)
                .unwrap_err()
                .to_string()
                .contains("dedicated streaming API")
        );
    }
}
