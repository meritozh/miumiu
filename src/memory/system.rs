//! Transport-independent operator access to evidence-first memory.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Weak};

use mmdb::context::ContextAccess;
use mmdb::memory::{MemoryPreview, MemoryQuery, OperatorMemoryHit, RecallBudget};
use mmdb::{Actor, OperationId, Scope, TemporalFacts};
use mmdb::memory::{
    ClaimDomain, ClaimId, CorrectUserClaim, EvidenceId, InspectedRecord, MemoryStore,
    NewRecallFeedback, OperationContext, PurgePreview as NativePurgePreview, RecallCaseId,
    RecallFeedback, RecallFeedbackKind, RecordRef, RecordRevisionPin, RememberUserClaim,
    RevisionSelector,
};
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OnceCell, OwnedMutexGuard};

use crate::memory::recall::memory_citation_from_native;
pub use crate::memory::recall::{MemoryCitation, MemoryEvidenceCitation};
use crate::memory::sources::{
    evidence_source_session_prefix, purge_cleanup, resolve_evidence, NS_EVIDENCE_SOURCES,
    NS_EVIDENCE_SOURCES_BY_SESSION,
};
pub use crate::memory::sources::{CanonicalRuntimeSourceKind, CanonicalRuntimeSourcePin};
use crate::runtime::store::RuntimeStore;

pub const DEFAULT_RECALL_CANDIDATES: usize = 25;

/// Retired with the Dream/Lawyer pipeline. Nothing reads it; era
/// reconciliation still clears records an older build left behind.
const NS_RETIRED_OUTBOX: &str = "assistant_memory.outbox.v1";
const NS_PURGE_PREVIEWS: &str = "assistant_memory.purge_previews.v1";
const NS_RUNTIME_ERA: &str = "assistant_memory.era.v1";
const RUNTIME_ERA_KEY: &[u8] = b"active";

const MEMORY_RUNTIME_NAMESPACES: &[&str] = &[
    NS_RETIRED_OUTBOX,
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecallBatch {
    pub case_id: RecallCaseId,
    pub case_revision: u64,
    pub hits: Vec<MemoryRecallHit>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MemoryRecallHit {
    Knowledge { preview: MemoryPreview },
    Evidence { citation: MemoryCitation },
}

impl fmt::Debug for MemoryRecallBatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryRecallBatch")
            .field("case_id", &self.case_id)
            .field("case_revision", &self.case_revision)
            .field("hit_count", &self.hits.len())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "selector", rename_all = "snake_case")]
pub enum PurgeSelector {
    Record { record: RecordRef },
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
    RecordRecallFeedback {
        operation_id: OperationId,
        recall_case_id: RecallCaseId,
        recall_case_revision: u64,
        candidate: Option<RecordRevisionPin>,
        kind: RecallFeedbackKind,
    },
    ResolveEvidenceSource {
        evidence_id: EvidenceId,
    },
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
        supersedes_relation_id: mmdb::memory::RelationId,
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
    RecallFeedbackRecorded {
        feedback: RecallFeedback,
    },
    EvidenceSourceResolved {
        pin: CanonicalRuntimeSourcePin,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
}

#[derive(Clone)]
pub struct RuntimeMemoryHandle(Arc<AssistantMemory>);

impl RuntimeMemoryHandle {
    /// Clear canonical chat sources only while no pinned memory evidence still
    /// references `session_id`.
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
struct MemoryScopeGates {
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

    async fn lock_evidence(&self, evidence_id: EvidenceId) -> OwnedMutexGuard<()> {
        self.lock_scope(evidence_gate_key(evidence_id)).await
    }
}

pub struct AssistantMemory {
    memory: Arc<MemoryStore>,
    runtime_state: Arc<StateStore>,
    era_ready: OnceCell<()>,
    scoped_gates: MemoryScopeGates,
}

impl AssistantMemory {
    pub fn new(memory: Arc<MemoryStore>, runtime_state: Arc<StateStore>) -> Self {
        Self {
            memory,
            runtime_state,
            era_ready: OnceCell::new(),
            scoped_gates: MemoryScopeGates::default(),
        }
    }

    pub fn runtime_handle(self: &Arc<Self>) -> RuntimeMemoryHandle {
        RuntimeMemoryHandle(Arc::clone(self))
    }

    /// Retire runtime projections left from an older memory era. Startup calls
    /// this; every operation also calls it, so a deferred cutover still finishes.
    pub(crate) async fn ensure_runtime_era(&self) -> anyhow::Result<()> {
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

    pub async fn execute_operator(
        &self,
        access: ContextAccess,
        command: OperatorMemoryCommand,
    ) -> anyhow::Result<MemoryResponse> {
        anyhow::ensure!(access.actor == Actor::Operator, "memory operator access is required");
        self.ensure_runtime_era().await?;
        match command {
            OperatorMemoryCommand::Recall { query, limit } => Ok(MemoryResponse::Recall {
                batch: self.recall(access, query, limit)?,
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
            OperatorMemoryCommand::ResolveEvidenceSource { evidence_id } => {
                let _evidence_guard = self.scoped_gates.lock_evidence(evidence_id).await;
                let (pin, bytes) =
                    resolve_evidence(&self.memory, &self.runtime_state, evidence_id)?;
                Ok(MemoryResponse::EvidenceSourceResolved { pin, bytes })
            }
        }
    }

    fn recall(
        &self,
        access: ContextAccess,
        query: String,
        limit: usize,
    ) -> anyhow::Result<MemoryRecallBatch> {
        validate_recall_request(&query, limit)?;
        let recalled = self.memory.scoped(access)?.recall_for_operator(MemoryQuery {
            text: query,
            seeds: Vec::new(),
            valid_at_ms: None,
            budget: RecallBudget { max_results: limit, ..RecallBudget::default() },
        })?;
        let hits = recalled.hits.into_iter().map(|hit| match hit {
            OperatorMemoryHit::Knowledge(preview) => Ok(MemoryRecallHit::Knowledge { preview }),
            OperatorMemoryHit::Evidence(citation) => Ok(MemoryRecallHit::Evidence {
                citation: memory_citation_from_native(citation, &self.runtime_state)?,
            }),
        }).collect::<anyhow::Result<Vec<_>>>()?;
        self.recall_batch(recalled.case_id, hits)
    }

    fn recall_batch(
        &self,
        case_id: RecallCaseId,
        hits: Vec<MemoryRecallHit>,
    ) -> anyhow::Result<MemoryRecallBatch> {
        let recall_case = self.memory.inspect_recall_case(case_id)?
            .ok_or_else(|| anyhow::anyhow!("new recall case is unavailable"))?;
        Ok(MemoryRecallBatch { case_id, case_revision: recall_case.revision, hits })
    }
}

fn evidence_gate_key(evidence_id: EvidenceId) -> String {
    format!("evidence:{evidence_id}")
}

fn validate_recall_request(query: &str, limit: usize) -> anyhow::Result<()> {
    anyhow::ensure!(!query.trim().is_empty(), "recall query must not be empty");
    anyhow::ensure!(limit > 0, "recall limit must be positive");
    anyhow::ensure!(
        limit <= DEFAULT_RECALL_CANDIDATES,
        "recall limit must not exceed {DEFAULT_RECALL_CANDIDATES}"
    );
    Ok(())
}

fn deterministic_operation_id(domain: &[u8], payload: &str) -> OperationId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&(payload.len() as u64).to_be_bytes());
    hasher.update(payload.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    OperationId(ulid::Ulid::from(u128::from_be_bytes(bytes)))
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
    use mmdb::Database;
    use mmdb::memory::{EvidenceClass, EvidenceLifecycle, NewEvidence};
    use serde_json::json;

    use crate::memory::sources::evidence_source_pin;
    use crate::memory::sources::test_support::pin_conversation_item;
    use crate::runtime::conversation::{ConversationItemContent, ConversationTurnRecord};
    use crate::runtime::run::RunKind;

    fn open_test_state(path: impl AsRef<std::path::Path>) -> StateStore {
        StateStore::open_path(path, 0, &crate::runtime::store::runtime_store_format()).unwrap()
    }

    fn test_env() -> (tempfile::TempDir, Arc<MemoryStore>, Arc<RuntimeStore>, Arc<AssistantMemory>) {
        let temp = tempfile::tempdir().unwrap();
        let memory = Database::create(temp.path().join("memory")).unwrap().memory().clone();
        let store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let system = Arc::new(AssistantMemory::new(memory.clone(), store.shared_state()));
        (temp, memory, store, system)
    }

    async fn op(system: &AssistantMemory, command: OperatorMemoryCommand) -> MemoryResponse {
        system.execute_operator(ContextAccess::new("local-user", Actor::Operator), command).await.unwrap()
    }

    /// Capture user evidence pinned to its canonical conversation item, the way
    /// the retired pipeline did, so the kept read, purge and clear paths have a pin.
    async fn seed_pinned_evidence(
        memory: &MemoryStore, store: &RuntimeStore, system: &AssistantMemory, session_id: &str, run_id: &str, text: &str,
    ) -> EvidenceId {
        system.ensure_runtime_era().await.unwrap();
        store.upsert_conversation_turn(&ConversationTurnRecord::new(session_id, run_id, RunKind::Chat, text)).await.unwrap();
        let evidence = memory.capture_evidence(OperationContext::new(Actor::User), NewEvidence {
            class: EvidenceClass::UserAssertion, scope: Scope::Personal, temporal: TemporalFacts::observed_at(1_700_000_000_000),
            lifecycle: EvidenceLifecycle::Direct, text: text.into(),
        }).unwrap();
        pin_conversation_item(store.state(), evidence.id, session_id, run_id, &format!("{run_id}:0")).unwrap();
        evidence.id
    }

    #[tokio::test]
    async fn recall_citations_carry_source_pins_that_resolve_until_the_source_changes() {
        let (temp, memory, store, system) = test_env();
        let exact = "CANONICAL_SOURCE_SENTINEL exact private source";
        let evidence_id = seed_pinned_evidence(&memory, &store, &system, "session-1", "pinned-user", exact).await;

        let recalled = system.recall(ContextAccess::new("local-user", Actor::Operator), "CANONICAL_SOURCE_SENTINEL".to_string(), 5).unwrap();
        let citation = recalled.hits.iter().find_map(|hit| match hit {
            MemoryRecallHit::Evidence { citation } if citation.evidence_ids.contains(&evidence_id) => Some(citation),
            _ => None,
        }).unwrap();
        let source = citation.evidence[0]
            .canonical_source.clone().expect("citation should retain a canonical runtime source pin");
        let MemoryResponse::EvidenceSourceResolved { pin, bytes } = op(&system, OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await
        else { panic!("expected resolved source") };
        assert_eq!((pin, bytes), (source, exact.as_bytes().to_vec()));

        drop(system);
        drop(store);
        let reopened_store = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let reopened = AssistantMemory::new(memory, reopened_store.shared_state());
        assert!(matches!(op(&reopened, OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await,
            MemoryResponse::EvidenceSourceResolved { bytes, .. } if bytes == exact.as_bytes()));
        let mut tampered = reopened_store.get_conversation_turn("session-1", "pinned-user").await.unwrap().unwrap();
        tampered.items[0].content = ConversationItemContent::UserMessage { text: "tampered".to_string(), attachments: Vec::new() };
        reopened_store.upsert_conversation_turn(&tampered).await.unwrap();
        assert!(reopened.execute_operator(ContextAccess::new("local-user", Actor::Operator), OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await.is_err());
    }

    #[tokio::test]
    async fn purging_evidence_revokes_source_resolution_and_unblocks_session_clear_across_reopen() {
        let (temp, memory, store, system) = test_env();
        let (memory_path, runtime_path) = (temp.path().join("memory"), temp.path().join("runtime"));
        let evidence_id = seed_pinned_evidence(&memory, &store, &system, "session-1", "purge-source", "canonical private source").await;
        assert!(matches!(op(&system, OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await, MemoryResponse::EvidenceSourceResolved { .. }));
        let clear = system.runtime_handle().clear_chat_session_data(&store, "session-1").await.unwrap_err();
        assert!(clear.to_string().contains("retained memory evidence"));
        let MemoryResponse::PurgePreview { preview_token, .. } = op(
            &system,
            OperatorMemoryCommand::PreviewPurge { selector: PurgeSelector::Record { record: RecordRef::Evidence(evidence_id) } },
        ).await else { panic!("unexpected purge preview response") };
        drop((system, memory, store));

        let memory = Database::open(&memory_path).unwrap().memory().clone();
        let store = Arc::new(RuntimeStore::open(&runtime_path).unwrap());
        let reopened = Arc::new(AssistantMemory::new(memory.clone(), store.shared_state()));
        op(&reopened, OperatorMemoryCommand::ConfirmPurge { preview_token }).await;

        assert!(reopened.execute_operator(ContextAccess::new("local-user", Actor::Operator), OperatorMemoryCommand::ResolveEvidenceSource { evidence_id }).await.is_err());
        assert!(evidence_source_pin(store.state(), evidence_id).unwrap().is_none());
        assert!(store.state().scan_prefix(NS_EVIDENCE_SOURCES_BY_SESSION, evidence_source_session_prefix("session-1"), 1).unwrap().is_empty());
        assert!(store.get_conversation_turn("session-1", "purge-source").await.unwrap().is_some());
        assert!(memory.inspect_evidence(evidence_id).unwrap().unwrap().text.is_none());
        reopened.runtime_handle().clear_chat_session_data(&store, "session-1").await.unwrap();
    }

    #[tokio::test]
    async fn startup_reconciliation_retires_projections_from_an_older_memory_era() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Database::create(temp.path().join("memory")).unwrap().memory().clone();
        let state = Arc::new(open_test_state(temp.path().join("runtime")));
        state.put(NS_RUNTIME_ERA, RUNTIME_ERA_KEY, serde_json::to_value(RuntimeMemoryEra {
            schema_version: 1, memory_era_id: "old-memory-era".to_string(),
        }).unwrap()).unwrap();
        state.put(NS_RETIRED_OUTBOX, b"job/old-run", json!({"oldEra": true})).unwrap();
        state.put(NS_EVIDENCE_SOURCES, b"old-evidence", json!({"sessionId": "session-1"})).unwrap();
        state.put("runtime.workflow_runs", b"workflow-1", json!({"status": "completed"})).unwrap();

        AssistantMemory::new(Arc::clone(&memory), Arc::clone(&state)).ensure_runtime_era().await.unwrap();
        assert!(state.get(NS_RETIRED_OUTBOX, b"job/old-run").unwrap().is_none());
        assert!(state.get(NS_EVIDENCE_SOURCES, b"old-evidence").unwrap().is_none());
        assert!(state.get("runtime.workflow_runs", b"workflow-1").unwrap().is_some());
        let marker: RuntimeMemoryEra = serde_json::from_value(state.get(NS_RUNTIME_ERA, RUNTIME_ERA_KEY).unwrap().unwrap().value).unwrap();
        assert_eq!(marker.memory_era_id, memory.era_id().to_string());
    }

    #[tokio::test]
    async fn operator_can_remember_inspect_correct_and_retry_retraction() {
        let (_temp, _memory, _store, system) = test_env();
        let MemoryResponse::Remembered { evidence_id, claim_id, claim_revision, .. } = op(&system, OperatorMemoryCommand::RememberUserClaim {
            operation_id: OperationId::new(), domain: UserClaimDomain::Preference,
            evidence_text: "I prefer jasmine tea".into(), proposition: "The owner prefers jasmine tea".into(), observed_at_ms: 1_700_000_000_000,
        }).await else { panic!("expected remembered response") };

        assert!(matches!(op(&system, OperatorMemoryCommand::Inspect { record: RecordRef::Claim(claim_id), revision: None }).await,
            MemoryResponse::Inspected { record } if matches!(*record, InspectedRecord::Claim(_))));

        let MemoryResponse::Corrected { correction_evidence_id, replacement_claim_id, replacement_claim_revision, .. } = op(
            &system, OperatorMemoryCommand::CorrectUserClaim {
                operation_id: OperationId::new(), claim_id, expected_revision: claim_revision,
                evidence_text: "Correction: I prefer oolong tea".into(), replacement_proposition: "The owner prefers oolong tea".into(), observed_at_ms: 1_700_000_000_100,
            },
        ).await else { panic!("expected corrected response") };
        assert!(correction_evidence_id != evidence_id && replacement_claim_id != claim_id);

        let cmd = OperatorMemoryCommand::Retract { record: RecordRef::Claim(replacement_claim_id), expected_revision: replacement_claim_revision };
        assert!(matches!(op(&system, cmd.clone()).await, MemoryResponse::Retraction { revision: 2, .. }));
        assert!(matches!(op(&system, cmd).await, MemoryResponse::Retraction { revision: 2, .. }));
    }

    #[tokio::test]
    async fn operator_recall_feedback_uses_native_authority() {
        let (_temp, memory, _store, system) = test_env();
        memory.capture_evidence(OperationContext::new(Actor::User), NewEvidence {
            class: EvidenceClass::UserAssertion, scope: Scope::Personal, temporal: TemporalFacts::observed_at(1_700_000_000_000),
            lifecycle: EvidenceLifecycle::Direct, text: "I prefer hand-picked oolong".into(),
        }).unwrap();
        let recalled = system.recall(ContextAccess::new("local-user", Actor::Operator), "hand-picked oolong".into(), 5).unwrap();
        let recall_case = memory.inspect_recall_case(recalled.case_id).unwrap().unwrap();

        let candidate = recall_case.candidates.first().unwrap();
        assert!(matches!(op(&system, OperatorMemoryCommand::RecordRecallFeedback {
            operation_id: OperationId::new(), recall_case_id: recall_case.id, recall_case_revision: recall_case.revision,
            candidate: Some(RecordRevisionPin { record: candidate.record, revision: candidate.revision }), kind: RecallFeedbackKind::Relevant,
        }).await, MemoryResponse::RecallFeedbackRecorded { feedback } if feedback.kind == RecallFeedbackKind::Relevant));
    }

    #[test]
    fn daemon_operator_wire_uses_base64_for_binary_payloads() {
        let response = MemoryResponse::EvidenceSourceResolved {
            pin: CanonicalRuntimeSourcePin {
                session_id: "session-1".into(), run_id: "run-1".into(), observed_state_revision: 1,
                source: CanonicalRuntimeSourceKind::ToolCall { tool_call_id: "tool-1".into() }, content_digest: [7; 32], byte_len: 4,
            },
            bytes: vec![0, 1, 2, 255],
        };
        let encoded = serde_json::to_value(&response).unwrap();
        assert!(encoded["bytes"].is_string());
        assert!(matches!(serde_json::from_value::<MemoryResponse>(encoded).unwrap(),
            MemoryResponse::EvidenceSourceResolved { bytes, .. } if bytes == vec![0, 1, 2, 255]));
    }
}
