//! Clean-slate, evidence-first memory storage.
//!
//! This module deliberately does not share records or persisted formats with the
//! legacy `MemoryNode` database. The manifest is checked before fjall is opened,
//! so an old or otherwise unrecognised root is never adopted accidentally.

use crate::store_format::{
    require_managed_store, StoreEraId, StoreFormatError, StoreLease,
    StoreManifest as OuterStoreManifest,
};
use fjall::{Config, Keyspace, PartitionCreateOptions, PartitionHandle, PersistMode};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use crate::now_ms;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use ulid::Ulid;

#[path = "context/mod.rs"]
pub mod context;

const PART_REVISIONS: &str = "native_revisions_v2";
const PART_HEADS: &str = "native_heads_v2";
const PART_INDEXES: &str = "native_indexes_v2";
const PART_ARTIFACT_SNAPSHOT_BLOBS: &str = "native_artifact_snapshot_blobs_v1";
const PART_PAYLOADS: &str = "native_erasable_payloads_v1";
const PART_LEXICAL_POSTINGS: &str = "native_lexical_postings_v1";

const IDX_PROPOSAL_SOURCES: u8 = 0x01;
const IDX_PENDING_PROPOSALS: u8 = 0x02;
const IDX_AWAITING_ADJUDICATION: u8 = 0x03;
const IDX_LATEST_PROPOSAL_REVIEW: u8 = 0x04;
const IDX_ARTIFACT_PASSAGE_ORDINALS: u8 = 0x05;
const IDX_ARTIFACT_BY_EVIDENCE: u8 = 0x06;
const IDX_RECALL_FEEDBACK: u8 = 0x07;
const IDX_RECALL_CASES: u8 = 0x08;
const IDX_NATIVE_METADATA: u8 = 0x09;
const IDX_OPERATIONS: u8 = 0x0a;
const IDX_AUDIT: u8 = 0x0b;
const IDX_LEXICAL_DOCS: u8 = 0x0c;
const IDX_DEPENDENCY: u8 = 0x0d;

const MAX_RECALL_LIMIT: usize = 100;
const MAX_RECALL_TERMS: usize = 64;
const MAX_RECALL_CANDIDATES: usize = 4_096;
pub const MAX_RECALL_SCOPES: usize = 32;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Exact observations may be larger than derived semantic text. This keeps a
/// normal long-form user turn lossless while retaining a hard per-record cap.
pub const MAX_EVIDENCE_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_RECALL_QUERY_BYTES: usize = 32 * 1024;
pub const MAX_EVIDENCE_SOURCES: usize = 64;
const MAX_INDEX_TERMS_PER_RECORD: usize = 8_192;
pub const MAX_PROPOSAL_CHANGES: usize = 128;
pub const MAX_PROPOSAL_ENCODED_BYTES: usize = 1024 * 1024;
pub const MAX_PROPOSAL_DEPENDENCY_EDGES: usize = 4_096;
pub const MAX_REVIEW_FINDINGS: usize = 64;
pub const MAX_REVIEW_PINS_PER_FINDING: usize = 64;
pub const MAX_OPERATOR_LIST_LIMIT: usize = 100;
pub const MAX_ENTITY_ALIASES: usize = 64;
pub const MAX_PROPOSAL_ALIASES: usize = 1_024;
pub const MAX_OPERATIONAL_FINGERPRINT_DOMAIN_BYTES: usize = 64;
pub const MAX_OPERATIONAL_FINGERPRINT_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_SOURCE_EVENT_ID_BYTES: usize = 256;
pub const MAX_ARTIFACT_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_ARTIFACT_LABEL_BYTES: usize = 1024;
pub const MAX_ARTIFACT_MEDIA_TYPE_BYTES: usize = 1024;
pub const MAX_ARTIFACT_PASSAGE_BATCH: usize = 512;
pub const MAX_ARTIFACT_PASSAGE_BATCH_BYTES: usize = 8 * 1024 * 1024;
pub const PURGE_PREVIEW_TTL_MS: i64 = 10 * 60 * 1_000;

macro_rules! id_type {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        pub struct $name(pub Ulid);

        impl $name {
            pub fn new() -> Self {
                Self(Ulid::new())
            }

            pub fn as_ulid(self) -> Ulid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_type!(EraId);
id_type!(OperationId);
id_type!(EvidenceId);
id_type!(ClaimId);
id_type!(RelationId);
id_type!(EntityId);
id_type!(RecallCaseId);
id_type!(AuditEventId);
id_type!(ProposalId);
id_type!(ProposalSourceJobId);
id_type!(ProposalDraftId);
id_type!(ProposalReviewCaseId);
id_type!(RecallFeedbackId);
id_type!(ArtifactCollectionId);
id_type!(ArtifactSnapshotId);
id_type!(ArtifactPassageId);

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    StoreFormat(#[from] StoreFormatError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("codec error: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("corrupt native memory store: {0}")]
    Corrupt(String),
    #[error("record not found: {0:?}")]
    NotFound(RecordRef),
    #[error("revision conflict: expected {expected}, current revision is {actual}")]
    RevisionConflict { expected: u64, actual: u64 },
    #[error("actor is not authorized for this operation")]
    Unauthorized,
    #[error("{0}")]
    InvalidInput(String),
}

pub type MemoryResult<T> = std::result::Result<T, MemoryError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Actor {
    User,
    Assistant,
    System,
    Operator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationContext {
    pub id: OperationId,
    pub actor: Actor,
}

impl OperationContext {
    pub fn new(actor: Actor) -> Self {
        Self {
            id: OperationId::new(),
            actor,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Scope {
    Personal,
    Session(Ulid),
    Artifact(Ulid),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemporalFacts {
    pub observed_at_ms: i64,
    pub source_at_ms: Option<i64>,
    pub valid_from_ms: Option<i64>,
    pub valid_to_ms: Option<i64>,
}

impl TemporalFacts {
    pub fn observed_at(observed_at_ms: i64) -> Self {
        Self {
            observed_at_ms,
            source_at_ms: None,
            valid_from_ms: None,
            valid_to_ms: None,
        }
    }

    fn validate(self) -> MemoryResult<()> {
        if let (Some(from), Some(to)) = (self.valid_from_ms, self.valid_to_ms) {
            if from >= to {
                return Err(MemoryError::InvalidInput(
                    "valid time must use a non-empty [from, to) interval".into(),
                ));
            }
        }
        Ok(())
    }

    fn contains_valid_time(self, at_ms: i64) -> bool {
        self.valid_from_ms.is_none_or(|from| at_ms >= from)
            && self.valid_to_ms.is_none_or(|to| at_ms < to)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordState {
    Active,
    Retracted,
    Superseded,
    Unsupported,
    Purged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RecordRef {
    Evidence(EvidenceId),
    Claim(ClaimId),
    Entity(EntityId),
    SemanticRelation(RelationId),
    Proposal(ProposalId),
    ProposalReview(ProposalReviewCaseId),
    ArtifactCollection(ArtifactCollectionId),
    ArtifactSnapshot(ArtifactSnapshotId),
    ArtifactPassage(ArtifactPassageId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RevisionSelector {
    Head,
    Exact(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceClass {
    UserAssertion,
    UserCorrection,
    ImportedSource,
    ToolObservation,
    ActionOutcome,
    AssistantCommitment,
    AssistantUtterance,
    SystemObservation,
    ArtifactSnapshot,
    ArtifactPassage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalTurnStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceLifecycle {
    Direct,
    TerminalTurn {
        /// Opaque caller-owned event or run identifier; never persisted raw.
        source_event_id: String,
        status: TerminalTurnStatus,
    },
}

/// Content-free lifecycle truth persisted in evidence headers and citations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceLifecycleTruth {
    Direct,
    TerminalTurn {
        source_event_digest: [u8; 32],
        status: TerminalTurnStatus,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimDomain {
    UserProfile,
    UserPreference,
    UserNote,
    ExternalFact,
    WorkspaceFact,
    SessionContext,
    ArtifactContent,
    SystemFact,
    AssistantCommitment,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewEvidence {
    pub class: EvidenceClass,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub lifecycle: EvidenceLifecycle,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceHeader {
    pub id: EvidenceId,
    pub class: EvidenceClass,
    pub captured_by: Actor,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub lifecycle: EvidenceLifecycleTruth,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactAvailabilityRevision<I> {
    pub id: I,
    pub revision: u64,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

pub type EvidenceAvailabilityRevision = ArtifactAvailabilityRevision<EvidenceId>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub header: EvidenceHeader,
    pub availability: EvidenceAvailabilityRevision,
    /// `None` means that the separately stored erasable payload is unavailable.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailabilityReceipt<I> {
    pub id: I,
    pub availability_revision: u64,
}

pub type EvidenceReceipt = AvailabilityReceipt<EvidenceId>;
pub type ArtifactCollectionReceipt = AvailabilityReceipt<ArtifactCollectionId>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateReceipt<I> {
    pub id: I,
    pub revision: u64,
    pub state: RecordState,
}

pub type ClaimReceipt = StateReceipt<ClaimId>;
pub type RelationReceipt = StateReceipt<RelationId>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewArtifactCollection {
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCollectionHeader {
    pub id: ArtifactCollectionId,
    pub scope: Scope,
    pub created_by: Actor,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCollectionRecord {
    pub header: ArtifactCollectionHeader,
    pub availability: ArtifactAvailabilityRevision<ArtifactCollectionId>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewArtifactSnapshot {
    pub collection_id: ArtifactCollectionId,
    pub expected_collection_revision: u64,
    pub temporal: TemporalFacts,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSnapshotHeader {
    pub id: ArtifactSnapshotId,
    pub collection_id: ArtifactCollectionId,
    pub evidence_id: EvidenceId,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub byte_len: u64,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSnapshotRecord {
    pub header: ArtifactSnapshotHeader,
    pub availability: ArtifactAvailabilityRevision<ArtifactSnapshotId>,
    pub media_type: Option<String>,
    pub content_digest: Option<[u8; 32]>,
    pub payload_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSnapshotBlob {
    pub id: ArtifactSnapshotId,
    pub media_type: String,
    pub content_digest: [u8; 32],
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSnapshotReceipt {
    pub id: ArtifactSnapshotId,
    pub availability_revision: u64,
    pub evidence: EvidenceReceipt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRange {
    pub start: u64,
    pub end_exclusive: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLocator {
    pub ordinal: u32,
    pub byte_range: Option<ArtifactRange>,
    pub page_range: Option<ArtifactRange>,
    pub time_range_ms: Option<ArtifactRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewArtifactPassage {
    pub locator: ArtifactLocator,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewArtifactPassageBatch {
    pub snapshot_id: ArtifactSnapshotId,
    pub expected_snapshot_revision: u64,
    pub passages: Vec<NewArtifactPassage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPassageHeader {
    pub id: ArtifactPassageId,
    pub collection_id: ArtifactCollectionId,
    pub snapshot_id: ArtifactSnapshotId,
    pub evidence_id: EvidenceId,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub locator: ArtifactLocator,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPassageRecord {
    pub header: ArtifactPassageHeader,
    pub availability: ArtifactAvailabilityRevision<ArtifactPassageId>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPassageReceipt {
    pub id: ArtifactPassageId,
    pub availability_revision: u64,
    pub evidence: EvidenceReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactPassageBatchReceipt {
    pub passages: Vec<ArtifactPassageReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArtifactEvidenceProvenance {
    Snapshot {
        collection_id: ArtifactCollectionId,
        snapshot_id: ArtifactSnapshotId,
        byte_len: u64,
    },
    Passage {
        collection_id: ArtifactCollectionId,
        snapshot_id: ArtifactSnapshotId,
        passage_id: ArtifactPassageId,
        locator: ArtifactLocator,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberUserClaim {
    pub domain: ClaimDomain,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub evidence_text: String,
    pub proposition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectUserClaim {
    pub target: ClaimId,
    pub expected_revision: u64,
    pub temporal: TemporalFacts,
    pub evidence_text: String,
    pub replacement_proposition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRevisionHeader {
    pub id: ClaimId,
    pub revision: u64,
    pub previous_revision: Option<u64>,
    pub domain: ClaimDomain,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub evidence_ids: Vec<EvidenceId>,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRecord {
    pub header: ClaimRevisionHeader,
    /// Purge removes this separately stored payload without rewriting history.
    pub proposition: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberReceipt {
    pub evidence: EvidenceReceipt,
    pub claim: ClaimReceipt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectionReceipt {
    pub evidence: EvidenceReceipt,
    pub superseded: RecordRevision,
    pub replacement: ClaimReceipt,
    pub supersedes_relation: RelationReceipt,
    pub invalidated: Vec<RecordRevision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Organization,
    Place,
    Work,
    Concept,
    Artifact,
    Event,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityRevisionHeader {
    pub id: EntityId,
    pub revision: u64,
    pub previous_revision: Option<u64>,
    pub kind: EntityKind,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub evidence_ids: Vec<EvidenceId>,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EntityPayload {
    canonical_name: String,
    aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityRecord {
    pub header: EntityRevisionHeader,
    pub canonical_name: Option<String>,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Supports,
    Contradicts,
    Supersedes,
    About,
    RefersTo,
    DerivedFrom,
    CanonicalizesTo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticRelationRevisionHeader {
    pub id: RelationId,
    pub revision: u64,
    pub previous_revision: Option<u64>,
    /// These three identity fields never change for a `RelationId`.
    pub from: RecordRef,
    pub to: RecordRef,
    pub kind: RelationKind,
    pub scope: Scope,
    pub evidence_ids: Vec<EvidenceId>,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticRelationRecord {
    pub header: SemanticRelationRevisionHeader,
    pub qualifier: Option<String>,
    pub payload_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InspectedRecord {
    Evidence(EvidenceRecord),
    Claim(ClaimRecord),
    Entity(EntityRecord),
    SemanticRelation(SemanticRelationRecord),
    Proposal(ProposalRecord),
    ProposalReview(ProposalReviewCase),
    ArtifactCollection(ArtifactCollectionRecord),
    ArtifactSnapshot(ArtifactSnapshotRecord),
    ArtifactPassage(ArtifactPassageRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallQuery {
    pub text: String,
    pub scopes: Vec<Scope>,
    pub valid_at_ms: Option<i64>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallCitation {
    pub record: RecordRef,
    pub revision: u64,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub evidence_ids: Vec<EvidenceId>,
    pub evidence: Vec<RecallEvidenceCitation>,
    pub text: String,
    pub exact_match: bool,
    pub matched_term_count: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallEvidenceCitation {
    pub id: EvidenceId,
    pub revision: u64,
    pub class: EvidenceClass,
    pub lifecycle: EvidenceLifecycleTruth,
    pub artifact: Option<ArtifactEvidenceProvenance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallResult {
    pub case_id: RecallCaseId,
    pub citations: Vec<RecallCitation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginTurnRecallResult {
    pub evidence: EvidenceReceipt,
    pub recall: RecallResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallCaseCandidate {
    pub record: RecordRef,
    pub revision: u64,
    pub rank: u32,
    pub exact_match: bool,
    pub matched_term_count: u32,
}

/// Structural trace only: no query, excerpt, terms, or free-form rationale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallCase {
    pub id: RecallCaseId,
    pub revision: u64,
    pub era_id: EraId,
    pub query_digest: [u8; 32],
    pub scopes: Vec<Scope>,
    pub candidates: Vec<RecallCaseCandidate>,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RecordRevisionPin {
    pub record: RecordRef,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EvidenceRevisionPin {
    pub id: EvidenceId,
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalStatus {
    PendingReview,
    ReviewedApprove,
    ReviewedReject,
    NeedsUser,
    Applied,
    Rejected,
    Stale,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalEndpoint {
    Draft(ProposalDraftId),
    Existing(RecordRevisionPin),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalChange {
    CreateClaim {
        draft_id: ProposalDraftId,
        domain: ClaimDomain,
        temporal: TemporalFacts,
        proposition: String,
        evidence_ids: Vec<EvidenceId>,
    },
    CreateEntity {
        draft_id: ProposalDraftId,
        kind: EntityKind,
        temporal: TemporalFacts,
        canonical_name: String,
        aliases: Vec<String>,
        evidence_ids: Vec<EvidenceId>,
    },
    CreateRelation {
        draft_id: ProposalDraftId,
        from: ProposalEndpoint,
        to: ProposalEndpoint,
        kind: RelationKind,
        evidence_ids: Vec<EvidenceId>,
        qualifier: Option<String>,
    },
    Retract {
        target: RecordRevisionPin,
    },
    Supersede {
        target: RecordRevisionPin,
        replacement: ProposalDraftId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProposalBundle {
    pub source_job_id: ProposalSourceJobId,
    pub scope: Scope,
    pub source_evidence: Vec<EvidenceRevisionPin>,
    pub changes: Vec<ProposalChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRevisionHeader {
    pub id: ProposalId,
    pub revision: u64,
    pub previous_revision: Option<u64>,
    pub source_job_id: ProposalSourceJobId,
    pub scope: Scope,
    pub status: ProposalStatus,
    /// Availability of the separately erasable proposal bundle.
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProposalPayload {
    source_evidence: Vec<EvidenceRevisionPin>,
    changes: Vec<ProposalChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub header: ProposalRevisionHeader,
    pub source_evidence: Vec<EvidenceRevisionPin>,
    pub changes: Option<Vec<ProposalChange>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalReceipt {
    pub id: ProposalId,
    pub revision: u64,
    pub status: ProposalStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProposalSourceIndex {
    proposal_id: ProposalId,
    input_digest: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProposalReviewPointer {
    review_case_id: ProposalReviewCaseId,
    revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalReviewVerdict {
    Approve,
    Reject,
    NeedsUser,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewFindingCode {
    EvidenceInsufficient,
    EvidenceContradiction,
    ScopeMismatch,
    TemporalConflict,
    DuplicateRecord,
    UnsafeMutation,
    AmbiguousIdentity,
    UnsupportedChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalReviewFinding {
    pub code: ReviewFindingCode,
    pub change_index: Option<u32>,
    pub pins: Vec<RecordRevisionPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewProposalReview {
    pub proposal_id: ProposalId,
    pub proposal_revision: u64,
    pub recall_case_id: RecallCaseId,
    pub recall_case_revision: u64,
    pub verdict: ProposalReviewVerdict,
    pub findings: Vec<ProposalReviewFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalReviewCaseHeader {
    pub id: ProposalReviewCaseId,
    pub revision: u64,
    pub previous_revision: Option<u64>,
    pub proposal_id: ProposalId,
    pub proposal_revision: u64,
    pub recall_case_id: RecallCaseId,
    pub recall_case_revision: u64,
    pub verdict: ProposalReviewVerdict,
    pub scope: Scope,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProposalReviewPayload {
    findings: Vec<ProposalReviewFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalReviewCase {
    pub header: ProposalReviewCaseHeader,
    pub findings: Option<Vec<ProposalReviewFinding>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalReviewReceipt {
    pub review_case_id: ProposalReviewCaseId,
    pub review_revision: u64,
    pub proposal: ProposalReceipt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProposalDecision {
    Accept,
    Reject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdjudicationAuthority {
    ExplicitOperator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalAdjudication {
    pub proposal_id: ProposalId,
    pub expected_proposal_revision: u64,
    pub review_case_id: ProposalReviewCaseId,
    pub expected_review_revision: u64,
    pub decision: ProposalDecision,
    pub authority: AdjudicationAuthority,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AppliedRecord {
    Claim(ClaimId),
    Entity(EntityId),
    SemanticRelation(RelationId),
}

impl AppliedRecord {
    fn as_record_ref(self) -> RecordRef {
        match self {
            Self::Claim(id) => RecordRef::Claim(id),
            Self::Entity(id) => RecordRef::Entity(id),
            Self::SemanticRelation(id) => RecordRef::SemanticRelation(id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftMapping {
    pub draft_id: ProposalDraftId,
    pub record: AppliedRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalAdjudicationReceipt {
    pub proposal: ProposalReceipt,
    pub draft_mappings: Vec<DraftMapping>,
    pub changed_records: Vec<RecordRevision>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecallFeedbackKind {
    Relevant,
    Irrelevant,
    Outdated,
    Unsafe,
    MissingExpectedRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRecallFeedback {
    pub recall_case_id: RecallCaseId,
    pub recall_case_revision: u64,
    pub candidate: Option<RecordRevisionPin>,
    pub kind: RecallFeedbackKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallFeedback {
    pub id: RecallFeedbackId,
    pub era_id: EraId,
    pub operation_id: OperationId,
    pub actor: Actor,
    pub recall_case_id: RecallCaseId,
    pub recall_case_revision: u64,
    pub candidate: Option<RecordRevisionPin>,
    pub kind: RecallFeedbackKind,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditAction {
    EvidenceCaptured,
    RecordRetracted,
    UserClaimRemembered,
    UserClaimCorrected,
    PurgeCommitted,
    ProposalSubmitted,
    ProposalReviewed,
    ProposalAdjudicated,
    RecallFeedbackRecorded,
    ArtifactCollectionCreated,
    ArtifactSnapshotImported,
    ArtifactPassagesCreated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdjudicationAudit {
    pub decision: ProposalDecision,
    pub authority: AdjudicationAuthority,
}

/// The audit header intentionally has no string or content-hash field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: AuditEventId,
    pub era_id: EraId,
    pub operation_id: OperationId,
    pub actor: Actor,
    pub action: AuditAction,
    pub subjects: Vec<RecordRef>,
    pub adjudication: Option<AdjudicationAudit>,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeDependency {
    pub record: RecordRef,
    pub expected_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgePreview {
    pub target: RecordRef,
    pub expected_revision: u64,
    /// Logical payload removals. LSM tombstones do not guarantee physical byte erasure.
    pub payloads_to_make_unavailable: u32,
    pub invalidations: Vec<PurgeDependency>,
    pub issued_at_ms: i64,
    pub expires_at_ms: i64,
    pub token: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordRevision {
    pub record: RecordRef,
    pub revision: u64,
    pub state: RecordState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeReceipt {
    pub target: RecordRevision,
    pub invalidated: Vec<RecordRevision>,
    /// Payloads made unreadable through the database API.
    pub payloads_made_unavailable: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetractionReceipt {
    pub target: RecordRevision,
    pub invalidated: Vec<RecordRevision>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeMetadata {
    store_era_id: String,
    digest_key: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HeadMeta {
    scope: Scope,
    state: RecordState,
    revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOperation {
    digest: [u8; 32],
    receipt: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LexicalDocument {
    term_hashes: Vec<[u8; 32]>,
    exact_hash: [u8; 32],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RelationPayload {
    qualifier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArtifactSnapshotPayload {
    media_type: String,
    content_digest: [u8; 32],
}

#[derive(Debug, Clone, Copy, Default)]
struct CandidateMatch {
    exact: bool,
    matched_terms: u32,
}

pub struct MemoryDatabase {
    keyspace: Keyspace,
    context: context::ContextPartitions,
    era_id: EraId,
    digest_key: [u8; 32],
    revisions: PartitionHandle,
    heads: PartitionHandle,
    indexes: PartitionHandle,
    artifact_snapshot_blobs: PartitionHandle,
    payloads: PartitionHandle,
    lexical_postings: PartitionHandle,
    write_lock: Mutex<()>,
    _lease: StoreLease,
}

impl MemoryDatabase {
    /// Create a fresh context store. Existing roots are never adopted or reset.
    pub fn create_context(root: impl AsRef<Path>) -> MemoryResult<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        match fs::symlink_metadata(root) {
            Ok(_) => {
                return Err(MemoryError::InvalidInput(format!(
                    "refusing to initialize an existing store root: {}",
                    root.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(MemoryError::Io(error)),
        }
        fs::create_dir(root)?;
        let store_era_id = StoreEraId::new();
        OuterStoreManifest::new(context::CONTEXT_STORE_FORMAT_ID, store_era_id)?.write_new(root)?;
        Self::open_with_lease(root, lease, true)
    }

    /// Open only an existing root with the exact clean-store marker and context
    /// format without converting or modifying an older format.
    /// The outer check happens before fjall sees the path.
    pub fn open_context(root: impl AsRef<Path>) -> MemoryResult<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        let allow_metadata_initialization = root_contains_only_outer_manifest(root)?;
        Self::open_with_lease(root, lease, allow_metadata_initialization)
    }

    fn open_with_lease(
        root: &Path,
        lease: StoreLease,
        allow_metadata_initialization: bool,
    ) -> MemoryResult<Self> {
        let managed = require_managed_store(root, context::CONTEXT_STORE_FORMAT_ID)?;
        let outer_store_era_id = managed.manifest().store_era_id().as_str().to_owned();
        let era_ulid = outer_store_era_id.parse::<Ulid>().map_err(|error| {
            MemoryError::Corrupt(format!("outer store era is not a ULID: {error}"))
        })?;
        let keyspace = Config::new(managed.canonical_root())
            .open()
            .map_err(|error| MemoryError::Storage(error.to_string()))?;
        let indexes = open_partition(&keyspace, PART_INDEXES)?;
        let metadata = load_or_create_native_metadata(
            &keyspace,
            &indexes,
            &outer_store_era_id,
            allow_metadata_initialization,
        )?;
        if metadata.store_era_id != outer_store_era_id {
            return Err(MemoryError::Corrupt(format!(
                "native metadata era {} does not match outer store era {outer_store_era_id}",
                metadata.store_era_id
            )));
        }
        Ok(Self {
            context: context::ContextPartitions::open(&keyspace)?,
            revisions: open_partition(&keyspace, PART_REVISIONS)?,
            heads: open_partition(&keyspace, PART_HEADS)?,
            indexes,
            artifact_snapshot_blobs: open_partition(&keyspace, PART_ARTIFACT_SNAPSHOT_BLOBS)?,
            payloads: open_partition(&keyspace, PART_PAYLOADS)?,
            lexical_postings: open_partition(&keyspace, PART_LEXICAL_POSTINGS)?,
            keyspace,
            era_id: EraId(era_ulid),
            digest_key: metadata.digest_key,
            write_lock: Mutex::new(()),
            _lease: lease,
        })
    }

    pub fn era_id(&self) -> EraId {
        self.era_id
    }

    /// Domain-separated, per-store keyed fingerprint for durable operational
    /// idempotency. The private key never crosses the database facade.
    pub fn operational_fingerprint(&self, domain: &str, input: &[u8]) -> MemoryResult<[u8; 32]> {
        if domain.is_empty() || domain.len() > MAX_OPERATIONAL_FINGERPRINT_DOMAIN_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "fingerprint domain must contain 1..={MAX_OPERATIONAL_FINGERPRINT_DOMAIN_BYTES} bytes"
            )));
        }
        if input.len() > MAX_OPERATIONAL_FINGERPRINT_INPUT_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "fingerprint input exceeds {MAX_OPERATIONAL_FINGERPRINT_INPUT_BYTES} bytes"
            )));
        }
        let mut separated = Vec::with_capacity(domain.len() + input.len() + 8);
        separated.extend_from_slice(&(domain.len() as u64).to_be_bytes());
        separated.extend_from_slice(domain.as_bytes());
        separated.extend_from_slice(input);
        Ok(self.index_hash(0x20, &separated))
    }

    pub fn capture_evidence(
        &self,
        operation: OperationContext,
        input: NewEvidence,
    ) -> MemoryResult<EvidenceReceipt> {
        let _guard = self.write_lock.lock();
        self.capture_evidence_locked(operation, input)
    }

    fn capture_evidence_locked(
        &self,
        operation: OperationContext,
        mut input: NewEvidence,
    ) -> MemoryResult<EvidenceReceipt> {
        input.temporal.validate()?;
        input.text = validate_bounded_text(input.text, "evidence text", MAX_EVIDENCE_TEXT_BYTES, false)?;
        validate_evidence_capture(operation.actor, input.class, &input.lifecycle)?;
        let digest = self.mutation_digest("capture_evidence", operation.actor, &input)?;
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let recorded_at_ms = crate::now_ms();
        let id = EvidenceId::new();
        let header = EvidenceHeader {
            id,
            class: input.class,
            captured_by: operation.actor,
            scope: input.scope,
            temporal: input.temporal,
            lifecycle: self.evidence_lifecycle_truth(&input.lifecycle),
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = EvidenceReceipt {
            id,
            availability_revision: 1,
        };
        let audit = self.new_audit_event(
            operation,
            AuditAction::EvidenceCaptured,
            vec![RecordRef::Evidence(id)],
            None,
            recorded_at_ms,
        );
        let mut batch = self.durable_batch();
        self.stage_evidence(&mut batch, &header, &input.text)?;
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn inspect_evidence(&self, id: EvidenceId) -> MemoryResult<Option<EvidenceRecord>> {
        self.inspect_evidence_at(id, None)
    }

    fn inspect_evidence_at(
        &self,
        id: EvidenceId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<EvidenceRecord>> {
        let Some((header, availability)) = self.inspect_versioned(RecordRef::Evidence(id), revision, "evidence")? else {
            return Ok(None);
        };
        let text = if availability.state == RecordState::Purged {
            None
        } else {
            get_payload(&self.payloads, RecordRef::Evidence(id))?
        };
        Ok(Some(EvidenceRecord {
            header,
            availability,
            text,
        }))
    }

    fn inspect_versioned<H: DeserializeOwned, I: DeserializeOwned>(
        &self,
        record: RecordRef,
        revision: Option<u64>,
        label: &str,
    ) -> MemoryResult<Option<(H, ArtifactAvailabilityRevision<I>)>> {
        let Some(header): Option<H> = self.get_rev(record, 0)? else {
            return Ok(None);
        };
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => (
                self.head_meta(record)
                    .map_err(|_| MemoryError::Corrupt(format!("{label} {record:?} has no head")))?
                    .revision,
                true,
            ),
        };
        let Some(avail): Option<ArtifactAvailabilityRevision<I>> = self.get_rev(record, rev)? else {
            return if strict {
                Err(MemoryError::Corrupt(format!(
                    "{label} {record:?} is missing availability revision {rev}"
                )))
            } else {
                Ok(None)
            };
        };
        Ok(Some((header, avail)))
    }

    fn inspect_revisioned<H: DeserializeOwned>(
        &self,
        record: RecordRef,
        revision: Option<u64>,
        label: &str,
    ) -> MemoryResult<Option<H>> {
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => match get_decoded::<HeadMeta>(&self.heads, record_key(record))? {
                Some(m) => (m.revision, true),
                None => return Ok(None),
            },
        };
        match self.get_rev(record, rev)? {
            Some(header) => Ok(Some(header)),
            None if strict => Err(MemoryError::Corrupt(format!(
                "{label} {record:?} is missing revision {rev}"
            ))),
            None => Ok(None),
        }
    }

    fn inspect_artifact_collection_at(
        &self,
        id: ArtifactCollectionId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactCollectionRecord>> {
        let record = RecordRef::ArtifactCollection(id);
        let Some((header, availability)) =
            self.inspect_versioned(record, revision, "artifact collection")?
        else {
            return Ok(None);
        };
        let label = if availability.state == RecordState::Purged {
            None
        } else {
            get_payload(&self.payloads, record)?
        };
        Ok(Some(ArtifactCollectionRecord {
            header,
            availability,
            label,
        }))
    }

    fn inspect_artifact_snapshot_at(
        &self,
        id: ArtifactSnapshotId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactSnapshotRecord>> {
        let record = RecordRef::ArtifactSnapshot(id);
        let Some((header, availability)) =
            self.inspect_versioned(record, revision, "artifact snapshot")?
        else {
            return Ok(None);
        };
        let payload: Option<ArtifactSnapshotPayload> =
            if availability.state == RecordState::Purged {
                None
            } else {
                get_decoded(&self.payloads, payload_key(record))?
            };
        Ok(Some(ArtifactSnapshotRecord {
            header,
            availability,
            media_type: payload.as_ref().map(|p| p.media_type.clone()),
            content_digest: payload.as_ref().map(|p| p.content_digest),
            payload_available: payload.is_some(),
        }))
    }

    /// Explicitly materialize and verify the exact snapshot bytes. Metadata,
    /// revision checks, retraction, and purge never call this method.
    pub fn materialize_artifact_snapshot(
        &self,
        id: ArtifactSnapshotId,
    ) -> MemoryResult<Option<ArtifactSnapshotBlob>> {
        self.materialize_artifact_snapshot_with_observer(id, || {})
    }

    fn materialize_artifact_snapshot_with_observer<F>(
        &self,
        id: ArtifactSnapshotId,
        after_metadata: F,
    ) -> MemoryResult<Option<ArtifactSnapshotBlob>>
    where
        F: FnOnce(),
    {
        // Keep metadata, erasable payload, and blob observation on the same side of any retract/purge.
        let _guard = self.write_lock.lock();
        let Some(record) = self.inspect_artifact_snapshot_at(id, None)? else {
            return Ok(None);
        };
        if !record.payload_available {
            return Ok(None);
        }
        let (Some(media_type), Some(content_digest)) = (record.media_type, record.content_digest) else {
            return Err(MemoryError::Corrupt(format!(
                "artifact snapshot {id} has incomplete metadata"
            )));
        };
        after_metadata();
        let Some(bytes) = self
            .artifact_snapshot_blobs
            .get(id_key(id.0))
            .map_err(storage_error)?
            .map(|value| value.to_vec())
        else {
            return Err(MemoryError::Corrupt(format!(
                "artifact snapshot {id} metadata exists without its blob"
            )));
        };
        if bytes.len() as u64 != record.header.byte_len
            || blake3::hash(&bytes).as_bytes() != &content_digest
        {
            return Err(MemoryError::Corrupt(format!(
                "artifact snapshot {id} blob does not match its erasable metadata"
            )));
        }
        Ok(Some(ArtifactSnapshotBlob {
            id,
            media_type,
            content_digest,
            bytes,
        }))
    }

    pub fn artifact_provenance_for_evidence(
        &self,
        evidence_id: EvidenceId,
    ) -> MemoryResult<Option<ArtifactEvidenceProvenance>> {
        get_decoded(
            &self.indexes,
            index_id_key(IDX_ARTIFACT_BY_EVIDENCE, evidence_id.0),
        )
    }

    fn inspect_artifact_passage_at(
        &self,
        id: ArtifactPassageId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactPassageRecord>> {
        let record = RecordRef::ArtifactPassage(id);
        let Some((header, availability)) =
            self.inspect_versioned(record, revision, "artifact passage")?
        else {
            return Ok(None);
        };
        let text = if availability.state == RecordState::Purged {
            None
        } else {
            get_payload(&self.payloads, record)?
        };
        Ok(Some(ArtifactPassageRecord {
            header,
            availability,
            text,
        }))
    }

    pub fn create_artifact_collection(
        &self,
        operation: OperationContext,
        mut input: NewArtifactCollection,
    ) -> MemoryResult<ArtifactCollectionReceipt> {
        require_artifact_actor(operation.actor)?;
        input.label = validate_bounded_text(
            input.label,
            "artifact label",
            MAX_ARTIFACT_LABEL_BYTES,
            false,
        )?;
        let digest = self.mutation_digest("create_artifact_collection", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let id = ArtifactCollectionId::new();
        let recorded_at_ms = crate::now_ms();
        let scope = Scope::Artifact(id.0);
        let header = ArtifactCollectionHeader {
            id,
            scope: scope.clone(),
            created_by: operation.actor,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ArtifactCollectionReceipt {
            id,
            availability_revision: 1,
        };
        let record = RecordRef::ArtifactCollection(id);
        let mut batch = self.durable_batch();
        self.put_initial_versioned(&mut batch, record, id, &header, scope, recorded_at_ms, operation.id)?;
        batch.insert(&self.payloads, payload_key(record), input.label.as_bytes());
        let audit = self.new_audit_event(
            operation,
            AuditAction::ArtifactCollectionCreated,
            vec![record],
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn import_artifact_snapshot(
        &self,
        operation: OperationContext,
        mut input: NewArtifactSnapshot,
    ) -> MemoryResult<ArtifactSnapshotReceipt> {
        require_artifact_actor(operation.actor)?;
        input.temporal.validate()?;
        input.media_type = validate_bounded_text(
            input.media_type,
            "artifact media type",
            MAX_ARTIFACT_MEDIA_TYPE_BYTES,
            false,
        )?;
        if input.bytes.is_empty() || input.bytes.len() > MAX_ARTIFACT_SNAPSHOT_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "artifact snapshot bytes must contain 1..={MAX_ARTIFACT_SNAPSHOT_BYTES} bytes"
            )));
        }
        let content_digest = *blake3::hash(&input.bytes).as_bytes();
        let digest = self.mutation_digest(
            "import_artifact_snapshot",
            operation.actor,
            &(
                input.collection_id,
                input.expected_collection_revision,
                input.temporal,
                &input.media_type,
                content_digest,
            ),
        )?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let collection_meta = self.head_meta(RecordRef::ArtifactCollection(input.collection_id))?;
        require_active_revision(&collection_meta, input.expected_collection_revision)?;

        let id = ArtifactSnapshotId::new();
        let evidence_id = EvidenceId::new();
        let recorded_at_ms = crate::now_ms();
        let scope = collection_meta.scope;
        let header = ArtifactSnapshotHeader {
            id,
            collection_id: input.collection_id,
            evidence_id,
            scope: scope.clone(),
            temporal: input.temporal,
            byte_len: input.bytes.len() as u64,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ArtifactSnapshotReceipt {
            id,
            availability_revision: 1,
            evidence: EvidenceReceipt {
                id: evidence_id,
                availability_revision: 1,
            },
        };
        let snapshot_ref = RecordRef::ArtifactSnapshot(id);
        let mut batch = self.durable_batch();
        self.put_initial_versioned(
            &mut batch,
            snapshot_ref,
            id,
            &header,
            scope.clone(),
            recorded_at_ms,
            operation.id,
        )?;
        batch.insert(
            &self.payloads,
            payload_key(snapshot_ref),
            encode(&ArtifactSnapshotPayload {
                media_type: input.media_type.clone(),
                content_digest,
            })?,
        );
        batch.insert(&self.artifact_snapshot_blobs, id_key(id.0), &input.bytes);
        self.stage_evidence(
            &mut batch,
            &EvidenceHeader {
                id: evidence_id,
                class: EvidenceClass::ArtifactSnapshot,
                captured_by: operation.actor,
                scope,
                temporal: input.temporal,
                lifecycle: EvidenceLifecycleTruth::Direct,
                recorded_at_ms,
                operation_id: operation.id,
            },
            &input.media_type,
        )?;
        self.insert_dependency(&mut batch, snapshot_ref, RecordRef::Evidence(evidence_id));
        self.insert_dependency(&mut batch, RecordRef::Evidence(evidence_id), snapshot_ref);
        self.insert_dependency(
            &mut batch,
            RecordRef::ArtifactCollection(input.collection_id),
            snapshot_ref,
        );
        batch.insert(
            &self.indexes,
            index_id_key(IDX_ARTIFACT_BY_EVIDENCE, evidence_id.0),
            encode(&ArtifactEvidenceProvenance::Snapshot {
                collection_id: input.collection_id,
                snapshot_id: id,
                byte_len: input.bytes.len() as u64,
            })?,
        );
        let audit = self.new_audit_event(
            operation,
            AuditAction::ArtifactSnapshotImported,
            vec![snapshot_ref, RecordRef::Evidence(evidence_id)],
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn create_artifact_passages(
        &self,
        operation: OperationContext,
        mut input: NewArtifactPassageBatch,
    ) -> MemoryResult<ArtifactPassageBatchReceipt> {
        require_artifact_actor(operation.actor)?;
        validate_artifact_passage_batch(&mut input)?;
        let digest = self.mutation_digest("create_artifact_passages", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let snapshot = self
            .inspect_artifact_snapshot_at(input.snapshot_id, None)?
            .ok_or(MemoryError::NotFound(RecordRef::ArtifactSnapshot(
                input.snapshot_id,
            )))?;
        require_active_revision(
            &HeadMeta {
                scope: snapshot.header.scope.clone(),
                state: snapshot.availability.state,
                revision: snapshot.availability.revision,
            },
            input.expected_snapshot_revision,
        )?;
        for passage in &input.passages {
            if passage
                .locator
                .byte_range
                .is_some_and(|range| range.end_exclusive > snapshot.header.byte_len)
            {
                return Err(MemoryError::InvalidInput(
                    "artifact passage byte range exceeds its snapshot".into(),
                ));
            }
            if self
                .indexes
                .get(artifact_passage_ordinal_key(
                    input.snapshot_id,
                    passage.locator.ordinal,
                ))
                .map_err(storage_error)?
                .is_some()
            {
                return Err(MemoryError::InvalidInput(format!(
                    "artifact snapshot {} already has passage ordinal {}",
                    input.snapshot_id, passage.locator.ordinal
                )));
            }
        }
        let recorded_at_ms = crate::now_ms();
        let mut batch = self.durable_batch();
        let mut receipts = Vec::with_capacity(input.passages.len());
        let mut subjects = Vec::with_capacity(input.passages.len() * 2);
        for passage in &input.passages {
            let id = ArtifactPassageId::new();
            let evidence_id = EvidenceId::new();
            let header = ArtifactPassageHeader {
                id,
                collection_id: snapshot.header.collection_id,
                snapshot_id: input.snapshot_id,
                evidence_id,
                scope: snapshot.header.scope.clone(),
                temporal: snapshot.header.temporal,
                locator: passage.locator,
                recorded_at_ms,
                operation_id: operation.id,
            };
            let passage_ref = RecordRef::ArtifactPassage(id);
            self.put_initial_versioned(
                &mut batch,
                passage_ref,
                id,
                &header,
                snapshot.header.scope.clone(),
                recorded_at_ms,
                operation.id,
            )?;
            batch.insert(&self.payloads, payload_key(passage_ref), passage.text.as_bytes());
            self.stage_evidence(
                &mut batch,
                &EvidenceHeader {
                    id: evidence_id,
                    class: EvidenceClass::ArtifactPassage,
                    captured_by: operation.actor,
                    scope: snapshot.header.scope.clone(),
                    temporal: snapshot.header.temporal,
                    lifecycle: EvidenceLifecycleTruth::Direct,
                    recorded_at_ms,
                    operation_id: operation.id,
                },
                &passage.text,
            )?;
            self.insert_dependency(&mut batch, passage_ref, RecordRef::Evidence(evidence_id));
            self.insert_dependency(&mut batch, RecordRef::Evidence(evidence_id), passage_ref);
            self.insert_dependency(
                &mut batch,
                RecordRef::ArtifactSnapshot(input.snapshot_id),
                passage_ref,
            );
            batch.insert(
                &self.indexes,
                artifact_passage_ordinal_key(input.snapshot_id, passage.locator.ordinal),
                id_key(id.0),
            );
            batch.insert(
                &self.indexes,
                index_id_key(IDX_ARTIFACT_BY_EVIDENCE, evidence_id.0),
                encode(&ArtifactEvidenceProvenance::Passage {
                    collection_id: snapshot.header.collection_id,
                    snapshot_id: input.snapshot_id,
                    passage_id: id,
                    locator: passage.locator,
                })?,
            );
            receipts.push(ArtifactPassageReceipt {
                id,
                availability_revision: 1,
                evidence: EvidenceReceipt {
                    id: evidence_id,
                    availability_revision: 1,
                },
            });
            subjects.push(passage_ref);
            subjects.push(RecordRef::Evidence(evidence_id));
        }
        let receipt = ArtifactPassageBatchReceipt { passages: receipts };
        let audit = self.new_audit_event(
            operation,
            AuditAction::ArtifactPassagesCreated,
            subjects,
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    /// Retract any active native record with revision CAS and cascading invalidation.
    pub fn retract(
        &self,
        operation: OperationContext,
        record: RecordRef,
        expected_revision: u64,
    ) -> MemoryResult<RetractionReceipt> {
        if operation.actor == Actor::Assistant {
            return Err(MemoryError::Unauthorized);
        }
        let digest = self.mutation_digest("retract", operation.actor, &(record, expected_revision))?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let meta = self.head_meta(record)?;
        if meta.revision != expected_revision {
            return Err(MemoryError::RevisionConflict {
                expected: expected_revision,
                actual: meta.revision,
            });
        }
        if meta.state != RecordState::Active {
            return Err(MemoryError::InvalidInput(
                "only an active record can be retracted".into(),
            ));
        }
        let dependencies = self.dependency_closure(record, false)?;
        let recorded_at_ms = crate::now_ms();
        let mut batch = self.durable_batch();
        let target = self.append_state_revision(
            &mut batch,
            record,
            expected_revision,
            RecordState::Retracted,
            operation.id,
            recorded_at_ms,
        )?;
        self.remove_lexical_document(&mut batch, record)?;
        let invalidated = self.invalidate_dependencies(
            &mut batch,
            &dependencies,
            operation.id,
            recorded_at_ms,
        )?;
        let receipt = RetractionReceipt { target, invalidated };
        let mut subjects = vec![record];
        subjects.extend(receipt.invalidated.iter().map(|entry| entry.record));
        let audit = self.new_audit_event(
            operation,
            AuditAction::RecordRetracted,
            subjects,
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    /// Atomically retain the user's assertion and activate the evidence-backed claim.
    pub fn remember_user_claim(
        &self,
        operation: OperationContext,
        mut input: RememberUserClaim,
    ) -> MemoryResult<RememberReceipt> {
        if operation.actor != Actor::User || !is_user_claim_domain(input.domain) {
            return Err(MemoryError::Unauthorized);
        }
        input.temporal.validate()?;
        input.evidence_text = validate_bounded_text(input.evidence_text, "evidence text", MAX_TEXT_BYTES, true)?;
        input.proposition = validate_bounded_text(input.proposition, "claim proposition", MAX_TEXT_BYTES, true)?;
        let digest = self.mutation_digest("remember_user_claim", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let recorded_at_ms = crate::now_ms();
        let evidence_id = EvidenceId::new();
        let claim_id = ClaimId::new();
        let receipt = RememberReceipt {
            evidence: EvidenceReceipt {
                id: evidence_id,
                availability_revision: 1,
            },
            claim: ClaimReceipt {
                id: claim_id,
                revision: 1,
                state: RecordState::Active,
            },
        };
        let mut batch = self.durable_batch();
        self.stage_user_evidence_and_claim(
            &mut batch,
            operation.id,
            evidence_id,
            EvidenceClass::UserAssertion,
            claim_id,
            input.domain,
            input.scope,
            input.temporal,
            recorded_at_ms,
            &input.evidence_text,
            &input.proposition,
        )?;
        let audit = self.new_audit_event(
            operation,
            AuditAction::UserClaimRemembered,
            vec![RecordRef::Evidence(evidence_id), RecordRef::Claim(claim_id)],
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    /// Atomically capture a user's correction, supersede the old claim, create
    /// its replacement and `Supersedes` relation, and invalidate dependents.
    pub fn correct_user_claim(
        &self,
        operation: OperationContext,
        mut input: CorrectUserClaim,
    ) -> MemoryResult<CorrectionReceipt> {
        if operation.actor != Actor::User {
            return Err(MemoryError::Unauthorized);
        }
        input.temporal.validate()?;
        input.evidence_text = validate_bounded_text(input.evidence_text, "evidence text", MAX_TEXT_BYTES, true)?;
        input.replacement_proposition = validate_bounded_text(
            input.replacement_proposition,
            "replacement proposition",
            MAX_TEXT_BYTES,
            true,
        )?;
        let digest = self.mutation_digest("correct_user_claim", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let current = self
            .inspect_claim_at(input.target, None)?
            .ok_or(MemoryError::NotFound(RecordRef::Claim(input.target)))?;
        if current.header.revision != input.expected_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.expected_revision,
                actual: current.header.revision,
            });
        }
        if current.header.state != RecordState::Active {
            return Err(MemoryError::InvalidInput(
                "only an active claim can be corrected".into(),
            ));
        }
        if !is_user_claim_domain(current.header.domain) {
            return Err(MemoryError::Unauthorized);
        }
        let dependencies = self.dependency_closure(RecordRef::Claim(input.target), false)?;
        let recorded_at_ms = crate::now_ms();
        let evidence_id = EvidenceId::new();
        let replacement_id = ClaimId::new();
        let relation_id = RelationId::new();

        let mut batch = self.durable_batch();
        let superseded = self.append_state_revision(
            &mut batch,
            RecordRef::Claim(input.target),
            input.expected_revision,
            RecordState::Superseded,
            operation.id,
            recorded_at_ms,
        )?;
        self.remove_lexical_document(&mut batch, RecordRef::Claim(input.target))?;
        let invalidated = self.invalidate_dependencies(
            &mut batch,
            &dependencies,
            operation.id,
            recorded_at_ms,
        )?;
        self.stage_user_evidence_and_claim(
            &mut batch,
            operation.id,
            evidence_id,
            EvidenceClass::UserCorrection,
            replacement_id,
            current.header.domain,
            current.header.scope.clone(),
            input.temporal,
            recorded_at_ms,
            &input.evidence_text,
            &input.replacement_proposition,
        )?;
        self.stage_relation(
            &mut batch,
            &SemanticRelationRevisionHeader {
                id: relation_id,
                revision: 1,
                previous_revision: None,
                from: RecordRef::Claim(replacement_id),
                to: RecordRef::Claim(input.target),
                kind: RelationKind::Supersedes,
                scope: current.header.scope,
                evidence_ids: vec![evidence_id],
                state: RecordState::Active,
                recorded_at_ms,
                operation_id: operation.id,
            },
            None,
        )?;

        let receipt = CorrectionReceipt {
            evidence: EvidenceReceipt {
                id: evidence_id,
                availability_revision: 1,
            },
            superseded,
            replacement: ClaimReceipt {
                id: replacement_id,
                revision: 1,
                state: RecordState::Active,
            },
            supersedes_relation: RelationReceipt {
                id: relation_id,
                revision: 1,
                state: RecordState::Active,
            },
            invalidated,
        };
        let mut subjects = vec![
            RecordRef::Evidence(evidence_id),
            RecordRef::Claim(input.target),
            RecordRef::Claim(replacement_id),
            RecordRef::SemanticRelation(relation_id),
        ];
        subjects.extend(receipt.invalidated.iter().map(|entry| entry.record));
        let audit = self.new_audit_event(
            operation,
            AuditAction::UserClaimCorrected,
            subjects,
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_user_evidence_and_claim(
        &self,
        batch: &mut fjall::Batch,
        operation_id: OperationId,
        evidence_id: EvidenceId,
        class: EvidenceClass,
        claim_id: ClaimId,
        domain: ClaimDomain,
        scope: Scope,
        temporal: TemporalFacts,
        recorded_at_ms: i64,
        evidence_text: &str,
        proposition: &str,
    ) -> MemoryResult<()> {
        self.stage_evidence(
            batch,
            &EvidenceHeader {
                id: evidence_id,
                class,
                captured_by: Actor::User,
                scope: scope.clone(),
                temporal,
                lifecycle: EvidenceLifecycleTruth::Direct,
                recorded_at_ms,
                operation_id,
            },
            evidence_text,
        )?;
        self.stage_claim(
            batch,
            &ClaimRevisionHeader {
                id: claim_id,
                revision: 1,
                previous_revision: None,
                domain,
                scope,
                temporal,
                evidence_ids: vec![evidence_id],
                state: RecordState::Active,
                recorded_at_ms,
                operation_id,
            },
            proposition,
        )
    }

    fn inspect_claim_at(
        &self,
        id: ClaimId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ClaimRecord>> {
        let record = RecordRef::Claim(id);
        let Some(header): Option<ClaimRevisionHeader> =
            self.inspect_revisioned(record, revision, "claim")?
        else {
            return Ok(None);
        };
        let proposition = if header.state == RecordState::Purged {
            None
        } else {
            get_payload(&self.payloads, record)?
        };
        Ok(Some(ClaimRecord {
            header,
            proposition,
        }))
    }

    fn inspect_semantic_relation_at(
        &self,
        id: RelationId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<SemanticRelationRecord>> {
        let record = RecordRef::SemanticRelation(id);
        let Some(header): Option<SemanticRelationRevisionHeader> =
            self.inspect_revisioned(record, revision, "relation")?
        else {
            return Ok(None);
        };
        let payload = if header.state == RecordState::Purged {
            None
        } else {
            get_decoded::<RelationPayload>(&self.payloads, payload_key(record))?
        };
        Ok(Some(SemanticRelationRecord {
            header,
            qualifier: payload.as_ref().and_then(|p| p.qualifier.clone()),
            payload_available: payload.is_some(),
        }))
    }

    fn inspect_entity_at(
        &self,
        id: EntityId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<EntityRecord>> {
        let record = RecordRef::Entity(id);
        let Some(header) = self.inspect_revisioned(record, revision, "entity")? else {
            return Ok(None);
        };
        let payload: Option<EntityPayload> = get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(EntityRecord {
            header,
            canonical_name: payload.as_ref().map(|p| p.canonical_name.clone()),
            aliases: payload.map_or_else(Vec::new, |p| p.aliases),
        }))
    }

    pub fn inspect_proposal(&self, id: ProposalId) -> MemoryResult<Option<ProposalRecord>> {
        self.inspect_proposal_revision(id, None)
    }

    fn inspect_proposal_revision(
        &self,
        id: ProposalId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ProposalRecord>> {
        let record = RecordRef::Proposal(id);
        let Some(header) = self.inspect_revisioned(record, revision, "proposal")? else {
            return Ok(None);
        };
        let payload: Option<ProposalPayload> = get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(ProposalRecord {
            header,
            source_evidence: payload
                .as_ref()
                .map_or_else(Vec::new, |p| p.source_evidence.clone()),
            changes: payload.map(|p| p.changes),
        }))
    }

    pub fn proposal_by_source_job(
        &self,
        source_job_id: ProposalSourceJobId,
    ) -> MemoryResult<Option<ProposalRecord>> {
        let Some(index): Option<ProposalSourceIndex> =
            get_decoded(&self.indexes, index_id_key(IDX_PROPOSAL_SOURCES, source_job_id.0))?
        else {
            return Ok(None);
        };
        self.inspect_proposal(index.proposal_id)
    }

    /// Bounded structural proposal headers in descending proposal-ID order.
    pub fn list_proposals(&self, limit: usize) -> MemoryResult<Vec<ProposalRevisionHeader>> {
        let limit = limit.min(MAX_OPERATOR_LIST_LIMIT);
        let mut proposals = Vec::with_capacity(limit);
        for item in self.heads.prefix([0x05]).rev().take(limit) {
            let (key, value) = item.map_err(storage_error)?;
            let id = ProposalId(ulid_from_id_key(&key[1..])?);
            let meta: HeadMeta = decode(&value)?;
            let header = self
                .get_rev(RecordRef::Proposal(id), meta.revision)?
                .ok_or_else(|| {
                    MemoryError::Corrupt(format!(
                        "proposal {id} is missing head revision {}",
                        meta.revision
                    ))
                })?;
            proposals.push(header);
        }
        Ok(proposals)
    }

    pub fn list_pending_proposals(
        &self,
        limit: usize,
    ) -> MemoryResult<Vec<ProposalRevisionHeader>> {
        self.list_indexed_proposals(IDX_PENDING_PROPOSALS, limit, |h| {
            h.state == RecordState::Active && h.status == ProposalStatus::PendingReview
        })
    }

    pub fn list_awaiting_adjudication(
        &self,
        limit: usize,
    ) -> MemoryResult<Vec<ProposalRevisionHeader>> {
        self.list_indexed_proposals(IDX_AWAITING_ADJUDICATION, limit, |h| {
            h.state == RecordState::Active && proposal_status_awaits_adjudication(h.status)
        })
    }

    fn list_indexed_proposals(
        &self,
        index_tag: u8,
        limit: usize,
        valid: fn(&ProposalRevisionHeader) -> bool,
    ) -> MemoryResult<Vec<ProposalRevisionHeader>> {
        let limit = limit.min(MAX_OPERATOR_LIST_LIMIT);
        let mut proposals = Vec::with_capacity(limit);
        for item in self.indexes.prefix([index_tag]).rev().take(limit) {
            let (key, _) = item.map_err(storage_error)?;
            let id = ProposalId(ulid_from_id_key(&key[1..])?);
            let proposal = self
                .inspect_proposal(id)?
                .ok_or_else(|| MemoryError::Corrupt(format!("proposal index points to missing {id}")))?;
            if !valid(&proposal.header) {
                return Err(MemoryError::Corrupt(format!(
                    "proposal index points to invalid state for {id}"
                )));
            }
            proposals.push(proposal.header);
        }
        Ok(proposals)
    }

    pub fn latest_proposal_review(
        &self,
        proposal_id: ProposalId,
    ) -> MemoryResult<Option<ProposalReviewCase>> {
        let Some(pointer): Option<ProposalReviewPointer> = get_decoded(
            &self.indexes,
            index_id_key(IDX_LATEST_PROPOSAL_REVIEW, proposal_id.0),
        )?
        else {
            return Ok(None);
        };
        self.inspect_proposal_review_revision(pointer.review_case_id, Some(pointer.revision))
    }

    fn inspect_proposal_review_revision(
        &self,
        id: ProposalReviewCaseId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ProposalReviewCase>> {
        let record = RecordRef::ProposalReview(id);
        let Some(header) = self.inspect_revisioned(record, revision, "proposal review")? else {
            return Ok(None);
        };
        let payload: Option<ProposalReviewPayload> =
            get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(ProposalReviewCase {
            header,
            findings: payload.map(|p| p.findings),
        }))
    }

    /// Inspect any native record at its head or exact durable revision.
    pub fn inspect(
        &self,
        record: RecordRef,
        revision: RevisionSelector,
    ) -> MemoryResult<Option<InspectedRecord>> {
        let rev = match revision {
            RevisionSelector::Head => match get_decoded::<HeadMeta>(&self.heads, record_key(record))? {
                Some(meta) => meta.revision,
                None => return Ok(None),
            },
            RevisionSelector::Exact(rev) => rev,
        };
        match record {
            RecordRef::Evidence(id) => self.inspect_evidence_at(id, Some(rev)).map(|r| r.map(InspectedRecord::Evidence)),
            RecordRef::Claim(id) => self.inspect_claim_at(id, Some(rev)).map(|r| r.map(InspectedRecord::Claim)),
            RecordRef::Entity(id) => self.inspect_entity_at(id, Some(rev)).map(|r| r.map(InspectedRecord::Entity)),
            RecordRef::SemanticRelation(id) => self.inspect_semantic_relation_at(id, Some(rev)).map(|r| r.map(InspectedRecord::SemanticRelation)),
            RecordRef::Proposal(id) => self.inspect_proposal_revision(id, Some(rev)).map(|r| r.map(InspectedRecord::Proposal)),
            RecordRef::ProposalReview(id) => self.inspect_proposal_review_revision(id, Some(rev)).map(|r| r.map(InspectedRecord::ProposalReview)),
            RecordRef::ArtifactCollection(id) => self.inspect_artifact_collection_at(id, Some(rev)).map(|r| r.map(InspectedRecord::ArtifactCollection)),
            RecordRef::ArtifactSnapshot(id) => self.inspect_artifact_snapshot_at(id, Some(rev)).map(|r| r.map(InspectedRecord::ArtifactSnapshot)),
            RecordRef::ArtifactPassage(id) => self.inspect_artifact_passage_at(id, Some(rev)).map(|r| r.map(InspectedRecord::ArtifactPassage)),
        }
    }

    /// Durably capture raw user evidence, then recall the pre-turn view under `write_lock`.
    pub fn begin_turn_recall(
        &self,
        operation: OperationContext,
        evidence: NewEvidence,
        query: RecallQuery,
    ) -> MemoryResult<BeginTurnRecallResult> {
        if operation.actor != Actor::User
            || !matches!(
                evidence.class,
                EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
            )
        {
            return Err(MemoryError::Unauthorized);
        }
        let _guard = self.write_lock.lock();
        let evidence = self.capture_evidence_locked(operation, evidence)?;
        let excluded = BTreeSet::from([RecordRef::Evidence(evidence.id)]);
        let recall = self.recall_locked(query, &excluded)?;
        Ok(BeginTurnRecallResult { evidence, recall })
    }

    pub fn recall(&self, query: RecallQuery) -> MemoryResult<RecallResult> {
        let _guard = self.write_lock.lock();
        self.recall_locked(query, &BTreeSet::new())
    }

    fn recall_locked(
        &self,
        mut query: RecallQuery,
        excluded: &BTreeSet<RecordRef>,
    ) -> MemoryResult<RecallResult> {
        query.scopes.sort();
        query.scopes.dedup();
        if query.scopes.is_empty() || query.scopes.len() > MAX_RECALL_SCOPES {
            return Err(MemoryError::InvalidInput(format!(
                "recall requires 1..={MAX_RECALL_SCOPES} visible scopes"
            )));
        }
        if query.text.len() > MAX_RECALL_QUERY_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "recall query exceeds {MAX_RECALL_QUERY_BYTES} bytes"
            )));
        }
        query.limit = query.limit.min(MAX_RECALL_LIMIT);
        let normalized = normalize_exact(&query.text);
        if normalized.is_empty() {
            return Err(MemoryError::InvalidInput(
                "recall requires lexical text".into(),
            ));
        }

        let mut candidates: BTreeMap<RecordRef, CandidateMatch> = BTreeMap::new();
        let exact_hash = self.index_hash(0x02, normalized.as_bytes());
        for record in self.posting_records(0x02, &exact_hash, excluded)? {
            candidates.entry(record).or_default().exact = true;
        }
        let terms: Vec<_> = tokenize(&query.text, true)
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .take(MAX_RECALL_TERMS)
            .collect();
        for term in terms {
            let hash = self.index_hash(0x01, term.as_bytes());
            for record in self.posting_records(0x01, &hash, excluded)? {
                if candidates.contains_key(&record) || candidates.len() < MAX_RECALL_CANDIDATES {
                    candidates.entry(record).or_default().matched_terms += 1;
                }
            }
        }

        let mut citations = Vec::new();
        for (record, matched) in candidates {
            if excluded.contains(&record) {
                continue;
            }
            let Some(mut citation) = self.recallable_record(record)? else {
                continue;
            };
            if !query.scopes.contains(&citation.scope)
                || query
                    .valid_at_ms
                    .is_some_and(|at| !citation.temporal.contains_valid_time(at))
            {
                continue;
            }
            citation.exact_match = matched.exact;
            citation.matched_term_count = matched.matched_terms;
            citations.push(citation);
        }
        citations.sort_by(|left, right| {
            right
                .exact_match
                .cmp(&left.exact_match)
                .then_with(|| right.matched_term_count.cmp(&left.matched_term_count))
                .then_with(|| right.temporal.observed_at_ms.cmp(&left.temporal.observed_at_ms))
                .then_with(|| left.record.cmp(&right.record))
        });
        citations.truncate(query.limit);

        let case_id = RecallCaseId::new();
        let case = RecallCase {
            id: case_id,
            revision: 1,
            era_id: self.era_id,
            query_digest: self.index_hash(0x03, &encode(&query)?),
            scopes: query.scopes,
            candidates: citations
                .iter()
                .enumerate()
                .map(|(rank, c)| RecallCaseCandidate {
                    record: c.record,
                    revision: c.revision,
                    rank: rank as u32,
                    exact_match: c.exact_match,
                    matched_term_count: c.matched_term_count,
                })
                .collect(),
            recorded_at_ms: crate::now_ms(),
        };
        let mut batch = self.durable_batch();
        batch.insert(
            &self.indexes,
            index_id_key(IDX_RECALL_CASES, case_id.0),
            encode(&case)?,
        );
        commit(batch)?;
        Ok(RecallResult { case_id, citations })
    }

    pub fn inspect_recall_case(&self, id: RecallCaseId) -> MemoryResult<Option<RecallCase>> {
        get_decoded(&self.indexes, index_id_key(IDX_RECALL_CASES, id.0))
    }

    pub fn submit_proposal(
        &self,
        operation: OperationContext,
        input: NewProposalBundle,
    ) -> MemoryResult<ProposalReceipt> {
        let input = normalize_proposal_bundle(input)?;
        let digest = self.mutation_digest("submit_proposal", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        if let Some(existing) = get_decoded::<ProposalSourceIndex>(
            &self.indexes,
            index_id_key(IDX_PROPOSAL_SOURCES, input.source_job_id.0),
        )? {
            if existing.input_digest != digest {
                return Err(MemoryError::InvalidInput(format!(
                    "source job {} already identifies a different proposal bundle",
                    input.source_job_id
                )));
            }
            let proposal = self
                .inspect_proposal(existing.proposal_id)?
                .ok_or_else(|| MemoryError::Corrupt("proposal source index is dangling".into()))?;
            let receipt = proposal_receipt(&proposal.header);
            let mut batch = self.durable_batch();
            self.insert_operation(&mut batch, operation.id, digest, &receipt)?;
            commit(batch)?;
            return Ok(receipt);
        }

        for pin in &input.source_evidence {
            match self.check_evidence_pin(*pin, &input.scope)? {
                None => return Err(MemoryError::InvalidInput(format!("evidence {} is unavailable", pin.id))),
                Some(false) => return Err(MemoryError::InvalidInput("record scopes do not match".into())),
                Some(true) => {}
            }
        }
        let existing_pins = proposal_existing_pins(&input.changes);
        for pin in &existing_pins {
            let meta = self.head_meta(pin.record)?;
            if meta.scope != input.scope {
                return Err(MemoryError::InvalidInput("record scopes do not match".into()));
            }
            if meta.state != RecordState::Active || meta.revision != pin.revision {
                return Err(MemoryError::RevisionConflict {
                    expected: pin.revision,
                    actual: meta.revision,
                });
            }
        }

        let recorded_at_ms = crate::now_ms();
        let id = ProposalId::new();
        let header = ProposalRevisionHeader {
            id,
            revision: 1,
            previous_revision: None,
            source_job_id: input.source_job_id,
            scope: input.scope.clone(),
            status: ProposalStatus::PendingReview,
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let payload = ProposalPayload {
            source_evidence: input.source_evidence.clone(),
            changes: input.changes,
        };
        let receipt = proposal_receipt(&header);
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalSubmitted,
            vec![RecordRef::Proposal(id)],
            None,
            recorded_at_ms,
        );
        let mut batch = self.durable_batch();
        self.put_rev(
            &mut batch,
            RecordRef::Proposal(id),
            1,
            &header,
            Some(&HeadMeta {
                scope: input.scope,
                state: RecordState::Active,
                revision: 1,
            }),
        )?;
        batch.insert(&self.indexes, index_id_key(IDX_PENDING_PROPOSALS, id.0), []);
        batch.insert(
            &self.indexes,
            index_id_key(IDX_PROPOSAL_SOURCES, input.source_job_id.0),
            encode(&ProposalSourceIndex {
                proposal_id: id,
                input_digest: digest,
            })?,
        );
        batch.insert(
            &self.payloads,
            payload_key(RecordRef::Proposal(id)),
            encode(&payload)?,
        );
        let deps: BTreeSet<_> = input
            .source_evidence
            .iter()
            .map(|pin| RecordRef::Evidence(pin.id))
            .chain(existing_pins.into_iter().map(|pin| pin.record))
            .collect();
        for source in deps {
            self.insert_dependency(&mut batch, source, RecordRef::Proposal(id));
        }
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn review_proposal(
        &self,
        operation: OperationContext,
        mut input: NewProposalReview,
    ) -> MemoryResult<ProposalReviewReceipt> {
        if !matches!(
            operation.actor,
            Actor::Assistant | Actor::System | Actor::Operator
        ) {
            return Err(MemoryError::Unauthorized);
        }
        normalize_review(&mut input)?;
        let digest = self.mutation_digest("review_proposal", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let proposal = self
            .inspect_proposal(input.proposal_id)?
            .ok_or(MemoryError::NotFound(RecordRef::Proposal(input.proposal_id)))?;
        if proposal.header.revision != input.proposal_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.proposal_revision,
                actual: proposal.header.revision,
            });
        }
        if proposal.header.state != RecordState::Active
            || proposal.header.status != ProposalStatus::PendingReview
            || proposal.changes.is_none()
        {
            return Err(MemoryError::InvalidInput(
                "only an available pending proposal can be reviewed".into(),
            ));
        }
        let change_count = proposal.changes.as_ref().map_or(0, Vec::len);
        if input
            .findings
            .iter()
            .any(|f| f.change_index.is_some_and(|i| i as usize >= change_count))
        {
            return Err(MemoryError::InvalidInput(
                "review finding change index is outside the pinned proposal".into(),
            ));
        }
        let recall_case = self
            .inspect_recall_case(input.recall_case_id)?
            .ok_or_else(|| MemoryError::InvalidInput("recall case does not exist".into()))?;
        if recall_case.revision != input.recall_case_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.recall_case_revision,
                actual: recall_case.revision,
            });
        }
        if !recall_case.scopes.contains(&proposal.header.scope) {
            return Err(MemoryError::InvalidInput("record scopes do not match".into()));
        }
        if input.verdict == ProposalReviewVerdict::Approve && !input.findings.is_empty() {
            return Err(MemoryError::InvalidInput(
                "an approve verdict cannot contain review findings".into(),
            ));
        }
        let allowed_pins = allowed_finding_pins(&proposal, &recall_case);
        for pin in input.findings.iter().flat_map(|f| &f.pins) {
            if !allowed_pins.contains(pin) {
                return Err(MemoryError::InvalidInput(
                    "review finding pins must come from exact proposal evidence or recall case candidates".into(),
                ));
            }
            let meta = self.head_meta(pin.record)?;
            if meta.scope != proposal.header.scope {
                return Err(MemoryError::InvalidInput("record scopes do not match".into()));
            }
            if meta.revision != pin.revision {
                return Err(MemoryError::RevisionConflict {
                    expected: pin.revision,
                    actual: meta.revision,
                });
            }
            if meta.state != RecordState::Active {
                return Err(MemoryError::InvalidInput(
                    "pinned record is no longer active".into(),
                ));
            }
        }

        let status = match input.verdict {
            ProposalReviewVerdict::Approve => ProposalStatus::ReviewedApprove,
            ProposalReviewVerdict::Reject => ProposalStatus::ReviewedReject,
            ProposalReviewVerdict::NeedsUser => ProposalStatus::NeedsUser,
            ProposalReviewVerdict::Unsupported => ProposalStatus::Unsupported,
        };
        let recorded_at_ms = crate::now_ms();
        let (proposal_header, proposal_receipt) =
            next_proposal_status(&proposal.header, status, operation.id, recorded_at_ms)?;

        let review_id = ProposalReviewCaseId::new();
        let review_header = ProposalReviewCaseHeader {
            id: review_id,
            revision: 1,
            previous_revision: None,
            proposal_id: input.proposal_id,
            proposal_revision: input.proposal_revision,
            recall_case_id: input.recall_case_id,
            recall_case_revision: input.recall_case_revision,
            verdict: input.verdict,
            scope: proposal.header.scope.clone(),
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ProposalReviewReceipt {
            review_case_id: review_id,
            review_revision: 1,
            proposal: proposal_receipt,
        };
        let mut batch = self.durable_batch();
        self.put_rev(
            &mut batch,
            RecordRef::Proposal(input.proposal_id),
            proposal_header.revision,
            &proposal_header,
            Some(&HeadMeta {
                scope: proposal.header.scope.clone(),
                state: proposal_header.state,
                revision: proposal_header.revision,
            }),
        )?;
        self.put_rev(
            &mut batch,
            RecordRef::ProposalReview(review_id),
            1,
            &review_header,
            Some(&HeadMeta {
                scope: proposal.header.scope,
                state: RecordState::Active,
                revision: 1,
            }),
        )?;
        batch.remove(
            &self.indexes,
            index_id_key(IDX_PENDING_PROPOSALS, input.proposal_id.0),
        );
        if proposal_status_awaits_adjudication(status) {
            batch.insert(
                &self.indexes,
                index_id_key(IDX_AWAITING_ADJUDICATION, input.proposal_id.0),
                [],
            );
        }
        batch.insert(
            &self.indexes,
            index_id_key(IDX_LATEST_PROPOSAL_REVIEW, input.proposal_id.0),
            encode(&ProposalReviewPointer {
                review_case_id: review_id,
                revision: 1,
            })?,
        );
        batch.insert(
            &self.payloads,
            payload_key(RecordRef::ProposalReview(review_id)),
            encode(&ProposalReviewPayload {
                findings: input.findings.clone(),
            })?,
        );
        let mut deps = BTreeSet::from([RecordRef::Proposal(input.proposal_id)]);
        deps.extend(recall_case.candidates.iter().map(|c| c.record));
        deps.extend(input.findings.iter().flat_map(|f| f.pins.iter().map(|p| p.record)));
        for source in deps {
            self.insert_dependency(&mut batch, source, RecordRef::ProposalReview(review_id));
        }
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalReviewed,
            vec![
                RecordRef::Proposal(input.proposal_id),
                RecordRef::ProposalReview(review_id),
            ],
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn adjudicate_proposal(
        &self,
        operation: OperationContext,
        input: ProposalAdjudication,
    ) -> MemoryResult<ProposalAdjudicationReceipt> {
        if operation.actor != Actor::Operator || input.authority != AdjudicationAuthority::ExplicitOperator {
            return Err(MemoryError::Unauthorized);
        }
        let digest = self.mutation_digest("adjudicate_proposal", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let proposal = self
            .inspect_proposal(input.proposal_id)?
            .ok_or(MemoryError::NotFound(RecordRef::Proposal(input.proposal_id)))?;
        if proposal.header.revision != input.expected_proposal_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.expected_proposal_revision,
                actual: proposal.header.revision,
            });
        }
        let Some(changes) = proposal.changes.clone() else {
            return Err(MemoryError::InvalidInput("proposal payload is unavailable".into()));
        };
        if proposal.header.status == ProposalStatus::Stale {
            return self.commit_adjudication_noop(operation, &proposal.header, None, digest, &input);
        }
        if proposal.header.state != RecordState::Active {
            return Err(MemoryError::InvalidInput("proposal workflow record is unavailable".into()));
        }

        let review = self
            .inspect_proposal_review_revision(input.review_case_id, None)?
            .ok_or(MemoryError::NotFound(RecordRef::ProposalReview(
                input.review_case_id,
            )))?;
        if review.header.revision != input.expected_review_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.expected_review_revision,
                actual: review.header.revision,
            });
        }
        if review.header.proposal_id != input.proposal_id
            || proposal.header.previous_revision != Some(review.header.proposal_revision)
        {
            return Err(MemoryError::InvalidInput(
                "review case does not pin the adjudicated proposal revision".into(),
            ));
        }

        if input.decision == ProposalDecision::Reject {
            return self.commit_adjudication_noop(
                operation,
                &proposal.header,
                Some(ProposalStatus::Rejected),
                digest,
                &input,
            );
        }
        if !matches!(
            proposal.header.status,
            ProposalStatus::ReviewedApprove | ProposalStatus::NeedsUser
        ) {
            return Err(MemoryError::InvalidInput(
                "proposal review status does not permit acceptance by this authority".into(),
            ));
        }

        let recall_case = self
            .inspect_recall_case(review.header.recall_case_id)?
            .ok_or_else(|| MemoryError::InvalidInput("pinned recall case is unavailable".into()))?;
        let Some(findings) = review.findings.as_ref() else {
            return Err(MemoryError::InvalidInput("review finding payload is unavailable".into()));
        };
        if review.header.verdict == ProposalReviewVerdict::Approve && !findings.is_empty() {
            return Err(MemoryError::InvalidInput(
                "an approve verdict cannot contain review findings".into(),
            ));
        }
        let allowed_pins = allowed_finding_pins(&proposal, &recall_case);
        let mut pins_current = review.header.state == RecordState::Active
            && recall_case.revision == review.header.recall_case_revision
            && recall_case.scopes.contains(&proposal.header.scope)
            && review.header.scope == proposal.header.scope;
        for source in &proposal.source_evidence {
            pins_current &= self.pin_is_current(RecordRevisionPin {
                record: RecordRef::Evidence(source.id),
                revision: source.revision,
            }, Some(&proposal.header.scope))?;
        }
        for pin in proposal_existing_pins(&changes) {
            pins_current &= self.pin_is_current(pin, Some(&proposal.header.scope))?;
        }
        for candidate in &recall_case.candidates {
            pins_current &= self.pin_is_current(RecordRevisionPin {
                record: candidate.record,
                revision: candidate.revision,
            }, None)?;
        }
        for pin in findings.iter().flat_map(|f| &f.pins) {
            pins_current &= allowed_pins.contains(pin)
                && self.pin_is_current(*pin, Some(&proposal.header.scope))?;
        }
        if !pins_current {
            return self.commit_adjudication_noop(
                operation,
                &proposal.header,
                Some(ProposalStatus::Stale),
                digest,
                &input,
            );
        }

        let evidence_classes =
            self.proposal_evidence_classes(&proposal.source_evidence, &proposal.header.scope)?;
        for change in &changes {
            if let ProposalChange::CreateClaim { domain, evidence_ids, .. } = change {
                for id in evidence_ids {
                    let class = evidence_classes.get(id).copied().ok_or_else(|| {
                        MemoryError::InvalidInput("proposed evidence is not pinned".into())
                    })?;
                    if !source_is_admissible(class, *domain) {
                        return Err(MemoryError::InvalidInput(format!(
                            "evidence {id} of class {class:?} is inadmissible for {domain:?}"
                        )));
                    }
                }
            }
        }

        let recorded_at_ms = crate::now_ms();
        let mut batch = self.durable_batch();
        batch.remove(
            &self.indexes,
            index_id_key(IDX_AWAITING_ADJUDICATION, proposal.header.id.0),
        );
        let mut draft_records = BTreeMap::new();
        let mut changed_records = Vec::new();

        // Pass 1: apply independent Claims and Entities (allocating all draft IDs too).
        for change in &changes {
            match change {
                ProposalChange::CreateClaim {
                    draft_id,
                    domain,
                    temporal,
                    proposition,
                    evidence_ids,
                } => {
                    let id = ClaimId::new();
                    draft_records.insert(*draft_id, AppliedRecord::Claim(id));
                    self.stage_claim(
                        &mut batch,
                        &ClaimRevisionHeader {
                            id,
                            revision: 1,
                            previous_revision: None,
                            domain: *domain,
                            scope: proposal.header.scope.clone(),
                            temporal: *temporal,
                            evidence_ids: evidence_ids.clone(),
                            state: RecordState::Active,
                            recorded_at_ms,
                            operation_id: operation.id,
                        },
                        proposition,
                    )?;
                    changed_records.push(RecordRevision {
                        record: RecordRef::Claim(id),
                        revision: 1,
                        state: RecordState::Active,
                    });
                }
                ProposalChange::CreateEntity {
                    draft_id,
                    kind,
                    temporal,
                    canonical_name,
                    aliases,
                    evidence_ids,
                } => {
                    let id = EntityId::new();
                    draft_records.insert(*draft_id, AppliedRecord::Entity(id));
                    let entity_ref = RecordRef::Entity(id);
                    let header = EntityRevisionHeader {
                        id,
                        revision: 1,
                        previous_revision: None,
                        kind: *kind,
                        scope: proposal.header.scope.clone(),
                        temporal: *temporal,
                        evidence_ids: evidence_ids.clone(),
                        state: RecordState::Active,
                        recorded_at_ms,
                        operation_id: operation.id,
                    };
                    self.put_rev(
                        &mut batch,
                        entity_ref,
                        1,
                        &header,
                        Some(&HeadMeta {
                            scope: proposal.header.scope.clone(),
                            state: RecordState::Active,
                            revision: 1,
                        }),
                    )?;
                    batch.insert(
                        &self.payloads,
                        payload_key(entity_ref),
                        encode(&EntityPayload {
                            canonical_name: canonical_name.clone(),
                            aliases: aliases.clone(),
                        })?,
                    );
                    for evidence_id in evidence_ids {
                        self.insert_dependency(&mut batch, RecordRef::Evidence(*evidence_id), entity_ref);
                    }
                    let mut index_text = String::with_capacity(canonical_name.len() + 64);
                    index_text.push_str(canonical_name);
                    for alias in aliases {
                        index_text.push(' ');
                        index_text.push_str(alias);
                    }
                    self.insert_lexical_document(&mut batch, entity_ref, &index_text)?;
                    changed_records.push(RecordRevision {
                        record: entity_ref,
                        revision: 1,
                        state: RecordState::Active,
                    });
                }
                ProposalChange::CreateRelation { draft_id, .. } => {
                    draft_records.insert(*draft_id, AppliedRecord::SemanticRelation(RelationId::new()));
                }
                ProposalChange::Retract { .. } | ProposalChange::Supersede { .. } => {}
            }
        }

        // Pass 2: apply Relations, Retractions, and Supersessions using resolved draft mappings.
        let mutation_targets: BTreeSet<_> = changes
            .iter()
            .filter_map(|c| match c {
                ProposalChange::Retract { target } | ProposalChange::Supersede { target, .. } => Some(target.record),
                _ => None,
            })
            .collect();
        let skip_invalidations: BTreeSet<_> = mutation_targets
            .into_iter()
            .chain([
                RecordRef::Proposal(input.proposal_id),
                RecordRef::ProposalReview(input.review_case_id),
            ])
            .collect();
        let mut invalidated_seen = BTreeSet::new();

        for change in &changes {
            match change {
                ProposalChange::CreateRelation {
                    draft_id,
                    from,
                    to,
                    kind,
                    evidence_ids,
                    qualifier,
                } => {
                    let AppliedRecord::SemanticRelation(id) = draft_records[draft_id] else {
                        unreachable!()
                    };
                    self.stage_relation(
                        &mut batch,
                        &SemanticRelationRevisionHeader {
                            id,
                            revision: 1,
                            previous_revision: None,
                            from: resolve_proposal_endpoint(*from, &draft_records)?,
                            to: resolve_proposal_endpoint(*to, &draft_records)?,
                            kind: *kind,
                            scope: proposal.header.scope.clone(),
                            evidence_ids: evidence_ids.clone(),
                            state: RecordState::Active,
                            recorded_at_ms,
                            operation_id: operation.id,
                        },
                        qualifier.clone(),
                    )?;
                    changed_records.push(RecordRevision {
                        record: RecordRef::SemanticRelation(id),
                        revision: 1,
                        state: RecordState::Active,
                    });
                }
                ProposalChange::Retract { target } | ProposalChange::Supersede { target, .. } => {
                    let (state, replacement) = match change {
                        ProposalChange::Retract { .. } => (RecordState::Retracted, None),
                        ProposalChange::Supersede { replacement, .. } => {
                            (RecordState::Superseded, Some(*replacement))
                        }
                        _ => unreachable!(),
                    };
                    let dependencies = self.dependency_closure(target.record, false)?;
                    let changed = self.append_state_revision(
                        &mut batch,
                        target.record,
                        target.revision,
                        state,
                        operation.id,
                        recorded_at_ms,
                    )?;
                    self.remove_lexical_document(&mut batch, target.record)?;
                    changed_records.push(changed);
                    if let Some(replacement) = replacement {
                        let from = draft_records
                            .get(&replacement)
                            .copied()
                            .map(AppliedRecord::as_record_ref)
                            .ok_or_else(|| {
                                MemoryError::InvalidInput("supersession replacement draft is unresolved".into())
                            })?;
                        let relation_id = RelationId::new();
                        let evidence_ids: Vec<_> = proposal.source_evidence.iter().map(|p| p.id).collect();
                        self.stage_relation(
                            &mut batch,
                            &SemanticRelationRevisionHeader {
                                id: relation_id,
                                revision: 1,
                                previous_revision: None,
                                from,
                                to: target.record,
                                kind: RelationKind::Supersedes,
                                scope: proposal.header.scope.clone(),
                                evidence_ids,
                                state: RecordState::Active,
                                recorded_at_ms,
                                operation_id: operation.id,
                            },
                            None,
                        )?;
                        changed_records.push(RecordRevision {
                            record: RecordRef::SemanticRelation(relation_id),
                            revision: 1,
                            state: RecordState::Active,
                        });
                    }
                    let new_deps: Vec<_> = dependencies
                        .into_iter()
                        .filter(|d| !skip_invalidations.contains(&d.record) && invalidated_seen.insert(d.record))
                        .collect();
                    changed_records.extend(self.invalidate_dependencies(
                        &mut batch,
                        &new_deps,
                        operation.id,
                        recorded_at_ms,
                    )?);
                }
                ProposalChange::CreateClaim { .. } | ProposalChange::CreateEntity { .. } => {}
            }
        }

        let draft_mappings = draft_records
            .into_iter()
            .map(|(draft_id, record)| DraftMapping { draft_id, record })
            .collect();
        let (next, proposal_receipt) = next_proposal_status(
            &proposal.header,
            ProposalStatus::Applied,
            operation.id,
            recorded_at_ms,
        )?;
        self.put_rev(
            &mut batch,
            RecordRef::Proposal(next.id),
            next.revision,
            &next,
            Some(&HeadMeta {
                scope: next.scope.clone(),
                state: next.state,
                revision: next.revision,
            }),
        )?;
        let result = ProposalAdjudicationReceipt {
            proposal: proposal_receipt,
            draft_mappings,
            changed_records,
        };
        let mut subjects = vec![RecordRef::Proposal(next.id)];
        subjects.extend(result.changed_records.iter().map(|entry| entry.record));
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalAdjudicated,
            subjects,
            Some(AdjudicationAudit {
                decision: input.decision,
                authority: input.authority,
            }),
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &result)?;
        Ok(result)
    }

    fn commit_adjudication_noop(
        &self,
        operation: OperationContext,
        header: &ProposalRevisionHeader,
        new_status: Option<ProposalStatus>,
        digest: [u8; 32],
        input: &ProposalAdjudication,
    ) -> MemoryResult<ProposalAdjudicationReceipt> {
        let recorded_at_ms = crate::now_ms();
        let mut batch = self.durable_batch();
        batch.remove(
            &self.indexes,
            index_id_key(IDX_AWAITING_ADJUDICATION, header.id.0),
        );
        let receipt = if let Some(status) = new_status {
            let (next, receipt) = next_proposal_status(header, status, operation.id, recorded_at_ms)?;
            self.put_rev(
                &mut batch,
                RecordRef::Proposal(next.id),
                next.revision,
                &next,
                Some(&HeadMeta {
                    scope: next.scope.clone(),
                    state: next.state,
                    revision: next.revision,
                }),
            )?;
            receipt
        } else {
            proposal_receipt(header)
        };
        let result = ProposalAdjudicationReceipt {
            proposal: receipt,
            draft_mappings: Vec::new(),
            changed_records: Vec::new(),
        };
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalAdjudicated,
            vec![RecordRef::Proposal(header.id)],
            Some(AdjudicationAudit {
                decision: input.decision,
                authority: input.authority,
            }),
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &result)?;
        Ok(result)
    }

    pub fn record_recall_feedback(
        &self,
        operation: OperationContext,
        input: NewRecallFeedback,
    ) -> MemoryResult<RecallFeedback> {
        if operation.actor == Actor::Assistant {
            return Err(MemoryError::Unauthorized);
        }
        match (input.kind, input.candidate) {
            (RecallFeedbackKind::MissingExpectedRecord, Some(_)) => {
                return Err(MemoryError::InvalidInput(
                    "missing-expected-record feedback must not name a candidate".into(),
                ));
            }
            (RecallFeedbackKind::MissingExpectedRecord, None) | (_, Some(_)) => {}
            (_, None) => {
                return Err(MemoryError::InvalidInput(
                    "candidate-specific recall feedback requires a candidate".into(),
                ));
            }
        }
        let digest = self.mutation_digest("record_recall_feedback", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let recall_case = self
            .inspect_recall_case(input.recall_case_id)?
            .ok_or_else(|| MemoryError::InvalidInput("recall case does not exist".into()))?;
        if recall_case.revision != input.recall_case_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.recall_case_revision,
                actual: recall_case.revision,
            });
        }
        if let Some(candidate) = input.candidate {
            if !recall_case
                .candidates
                .iter()
                .any(|p| p.record == candidate.record && p.revision == candidate.revision)
            {
                return Err(MemoryError::InvalidInput(
                    "feedback candidate is not pinned by the recall case".into(),
                ));
            }
        }
        let feedback = RecallFeedback {
            id: RecallFeedbackId::new(),
            era_id: self.era_id,
            operation_id: operation.id,
            actor: operation.actor,
            recall_case_id: input.recall_case_id,
            recall_case_revision: input.recall_case_revision,
            candidate: input.candidate,
            kind: input.kind,
            recorded_at_ms: crate::now_ms(),
        };
        let mut batch = self.durable_batch();
        batch.insert(
            &self.indexes,
            index_id_key(IDX_RECALL_FEEDBACK, feedback.id.0),
            encode(&feedback)?,
        );
        let audit = self.new_audit_event(
            operation,
            AuditAction::RecallFeedbackRecorded,
            input.candidate.map_or_else(Vec::new, |pin| vec![pin.record]),
            None,
            feedback.recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &feedback)?;
        Ok(feedback)
    }

    pub fn preview_purge(&self, actor: Actor, target: RecordRef) -> MemoryResult<PurgePreview> {
        if actor != Actor::Operator {
            return Err(MemoryError::Unauthorized);
        }
        let _guard = self.write_lock.lock();
        let issued_at_ms = crate::now_ms();
        let expires_at_ms = issued_at_ms
            .checked_add(PURGE_PREVIEW_TTL_MS)
            .ok_or_else(|| MemoryError::Corrupt("purge preview time overflow".into()))?;
        self.build_purge_preview_at(target, issued_at_ms, expires_at_ms)
    }

    pub fn commit_purge(
        &self,
        operation: OperationContext,
        preview: PurgePreview,
    ) -> MemoryResult<PurgeReceipt> {
        if operation.actor != Actor::Operator {
            return Err(MemoryError::Unauthorized);
        }
        let digest = self.mutation_digest("commit_purge", operation.actor, &preview)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let current_time_ms = crate::now_ms();
        if current_time_ms < preview.issued_at_ms {
            return Err(MemoryError::InvalidInput(format!(
                "purge preview is not valid before {}ms (now {current_time_ms}ms)",
                preview.issued_at_ms
            )));
        }
        if current_time_ms >= preview.expires_at_ms {
            return Err(MemoryError::InvalidInput(format!(
                "purge preview expired at {}ms (now {current_time_ms}ms)",
                preview.expires_at_ms
            )));
        }
        if preview.issued_at_ms.checked_add(PURGE_PREVIEW_TTL_MS) != Some(preview.expires_at_ms)
            || self.build_purge_preview_at(
                preview.target,
                preview.issued_at_ms,
                preview.expires_at_ms,
            )? != preview
        {
            return Err(MemoryError::InvalidInput(
                "purge preview no longer matches current state".into(),
            ));
        }

        let recorded_at_ms = crate::now_ms();
        let mut batch = self.durable_batch();
        let target = self.append_state_revision(
            &mut batch,
            preview.target,
            preview.expected_revision,
            RecordState::Purged,
            operation.id,
            recorded_at_ms,
        )?;
        self.remove_lexical_document(&mut batch, preview.target)?;
        self.remove_record_payload(&mut batch, preview.target);

        let mut invalidated = Vec::with_capacity(preview.invalidations.len());
        for dependency in &preview.invalidations {
            if self.head_meta(dependency.record)?.state == RecordState::Active {
                invalidated.push(self.append_state_revision(
                    &mut batch,
                    dependency.record,
                    dependency.expected_revision,
                    RecordState::Unsupported,
                    operation.id,
                    recorded_at_ms,
                )?);
            }
            self.remove_lexical_document(&mut batch, dependency.record)?;
            self.remove_record_payload(&mut batch, dependency.record);
        }
        let receipt = PurgeReceipt {
            target,
            invalidated,
            payloads_made_unavailable: preview.payloads_to_make_unavailable,
        };
        let mut subjects = vec![preview.target];
        subjects.extend(preview.invalidations.iter().map(|entry| entry.record));
        let audit = self.new_audit_event(
            operation,
            AuditAction::PurgeCommitted,
            subjects,
            None,
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn audit_events(&self, limit: usize) -> MemoryResult<Vec<AuditEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        for item in self.indexes.prefix([IDX_AUDIT]).take(limit) {
            let (_, value) = item.map_err(storage_error)?;
            events.push(decode(&value)?);
        }
        Ok(events)
    }

    fn remove_record_payload(&self, batch: &mut fjall::Batch, record: RecordRef) {
        batch.remove(&self.payloads, payload_key(record));
        if let RecordRef::ArtifactSnapshot(id) = record {
            batch.remove(&self.artifact_snapshot_blobs, id_key(id.0));
        }
    }

    fn mutation_digest<T: Serialize>(
        &self,
        mutation: &'static str,
        actor: Actor,
        input: &T,
    ) -> MemoryResult<[u8; 32]> {
        #[derive(Serialize)]
        struct DigestInput<'a, T> {
            mutation: &'a str,
            actor: Actor,
            input: &'a T,
        }
        let bytes = encode(&DigestInput { mutation, actor, input })?;
        Ok(*blake3::keyed_hash(&self.digest_key, &bytes).as_bytes())
    }

    fn replayed_operation<T: DeserializeOwned>(
        &self,
        id: OperationId,
        digest: [u8; 32],
    ) -> MemoryResult<Option<T>> {
        let Some(stored): Option<StoredOperation> =
            get_decoded(&self.indexes, index_id_key(IDX_OPERATIONS, id.0))?
        else {
            return Ok(None);
        };
        if stored.digest != digest {
            return Err(MemoryError::InvalidInput(format!(
                "operation {id} was already used for a different mutation"
            )));
        }
        Ok(Some(serde_json::from_value(stored.receipt)?))
    }

    fn insert_operation<T: Serialize>(
        &self,
        batch: &mut fjall::Batch,
        id: OperationId,
        digest: [u8; 32],
        receipt: &T,
    ) -> MemoryResult<()> {
        let stored = StoredOperation {
            digest,
            receipt: serde_json::to_value(receipt)?,
        };
        batch.insert(&self.indexes, index_id_key(IDX_OPERATIONS, id.0), encode(&stored)?);
        Ok(())
    }

    pub(crate) fn durable_batch(&self) -> fjall::Batch {
        self.keyspace.batch().durability(Some(PersistMode::SyncAll))
    }

    fn new_audit_event(
        &self,
        operation: OperationContext,
        action: AuditAction,
        subjects: Vec<RecordRef>,
        adjudication: Option<AdjudicationAudit>,
        recorded_at_ms: i64,
    ) -> AuditEvent {
        AuditEvent {
            id: AuditEventId::new(),
            era_id: self.era_id,
            operation_id: operation.id,
            actor: operation.actor,
            action,
            subjects,
            adjudication,
            recorded_at_ms,
        }
    }

    fn commit_op_with_audit<T: Serialize>(
        &self,
        mut batch: fjall::Batch,
        id: OperationId,
        digest: [u8; 32],
        audit: &AuditEvent,
        receipt: &T,
    ) -> MemoryResult<()> {
        batch.insert(&self.indexes, audit_key(audit), encode(audit)?);
        self.insert_operation(&mut batch, id, digest, receipt)?;
        commit(batch)
    }

    fn head_meta(&self, record: RecordRef) -> MemoryResult<HeadMeta> {
        get_decoded(&self.heads, record_key(record))?.ok_or(MemoryError::NotFound(record))
    }

    fn get_rev<T: DeserializeOwned>(&self, record: RecordRef, revision: u64) -> MemoryResult<Option<T>> {
        get_decoded(&self.revisions, record_rev_key(record, revision))
    }

    fn put_rev<T: Serialize>(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        revision: u64,
        value: &T,
        head: Option<&HeadMeta>,
    ) -> MemoryResult<()> {
        batch.insert(&self.revisions, record_rev_key(record, revision), encode(value)?);
        if let Some(head) = head {
            batch.insert(&self.heads, record_key(record), encode(head)?);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn put_initial_versioned<H: Serialize, I: Serialize + Copy>(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        id: I,
        header: &H,
        scope: Scope,
        recorded_at_ms: i64,
        operation_id: OperationId,
    ) -> MemoryResult<()> {
        self.put_rev(batch, record, 0, header, None)?;
        self.put_rev(
            batch,
            record,
            1,
            &ArtifactAvailabilityRevision {
                id,
                revision: 1,
                state: RecordState::Active,
                recorded_at_ms,
                operation_id,
            },
            Some(&HeadMeta {
                scope,
                state: RecordState::Active,
                revision: 1,
            }),
        )
    }

    fn insert_dependency(&self, batch: &mut fjall::Batch, source: RecordRef, dependent: RecordRef) {
        batch.insert(&self.indexes, dependency_key(source, dependent), []);
    }

    fn stage_evidence(
        &self,
        batch: &mut fjall::Batch,
        header: &EvidenceHeader,
        text: &str,
    ) -> MemoryResult<()> {
        let record = RecordRef::Evidence(header.id);
        self.put_initial_versioned(
            batch,
            record,
            header.id,
            header,
            header.scope.clone(),
            header.recorded_at_ms,
            header.operation_id,
        )?;
        batch.insert(&self.payloads, payload_key(record), text.as_bytes());
        self.insert_lexical_document(batch, record, text)
    }

    fn stage_claim(
        &self,
        batch: &mut fjall::Batch,
        header: &ClaimRevisionHeader,
        proposition: &str,
    ) -> MemoryResult<()> {
        let record = RecordRef::Claim(header.id);
        self.put_rev(
            batch,
            record,
            header.revision,
            header,
            Some(&HeadMeta {
                scope: header.scope.clone(),
                state: header.state,
                revision: header.revision,
            }),
        )?;
        batch.insert(&self.payloads, payload_key(record), proposition.as_bytes());
        for evidence_id in &header.evidence_ids {
            self.insert_dependency(batch, RecordRef::Evidence(*evidence_id), record);
        }
        self.insert_lexical_document(batch, record, proposition)
    }

    fn stage_relation(
        &self,
        batch: &mut fjall::Batch,
        header: &SemanticRelationRevisionHeader,
        qualifier: Option<String>,
    ) -> MemoryResult<()> {
        let record = RecordRef::SemanticRelation(header.id);
        self.put_rev(
            batch,
            record,
            header.revision,
            header,
            Some(&HeadMeta {
                scope: header.scope.clone(),
                state: header.state,
                revision: header.revision,
            }),
        )?;
        batch.insert(
            &self.payloads,
            payload_key(record),
            encode(&RelationPayload { qualifier })?,
        );
        for source in std::iter::once(header.from)
            .chain(std::iter::once(header.to))
            .chain(header.evidence_ids.iter().copied().map(RecordRef::Evidence))
        {
            self.insert_dependency(batch, source, record);
        }
        Ok(())
    }

    fn insert_lexical_document(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        text: &str,
    ) -> MemoryResult<()> {
        let mut term_hashes = BTreeSet::new();
        for term in tokenize(text, true) {
            term_hashes.insert(self.index_hash(0x01, term.as_bytes()));
            if term_hashes.len() == MAX_INDEX_TERMS_PER_RECORD {
                break;
            }
        }
        let term_hashes: Vec<_> = term_hashes.into_iter().collect();
        let exact_hash = self.index_hash(0x02, normalize_exact(text).as_bytes());
        let document = LexicalDocument {
            term_hashes,
            exact_hash,
        };
        batch.insert(&self.indexes, lexical_doc_key(record), encode(&document)?);
        for term_hash in &document.term_hashes {
            batch.insert(&self.lexical_postings, posting_key(0x01, term_hash, record), []);
        }
        batch.insert(
            &self.lexical_postings,
            posting_key(0x02, &document.exact_hash, record),
            [],
        );
        Ok(())
    }

    fn remove_lexical_document(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
    ) -> MemoryResult<()> {
        let key = lexical_doc_key(record);
        let Some(document): Option<LexicalDocument> = get_decoded(&self.indexes, &key)? else {
            return Ok(());
        };
        for term_hash in &document.term_hashes {
            batch.remove(&self.lexical_postings, posting_key(0x01, term_hash, record));
        }
        batch.remove(
            &self.lexical_postings,
            posting_key(0x02, &document.exact_hash, record),
        );
        batch.remove(&self.indexes, key);
        Ok(())
    }

    fn index_hash(&self, domain: u8, value: &[u8]) -> [u8; 32] {
        let mut input = Vec::with_capacity(value.len() + 1);
        input.push(domain);
        input.extend_from_slice(value);
        *blake3::keyed_hash(&self.digest_key, &input).as_bytes()
    }

    fn evidence_lifecycle_truth(&self, lifecycle: &EvidenceLifecycle) -> EvidenceLifecycleTruth {
        match lifecycle {
            EvidenceLifecycle::Direct => EvidenceLifecycleTruth::Direct,
            EvidenceLifecycle::TerminalTurn {
                source_event_id,
                status,
            } => EvidenceLifecycleTruth::TerminalTurn {
                source_event_digest: self.index_hash(0x05, source_event_id.as_bytes()),
                status: *status,
            },
        }
    }

    fn posting_records(
        &self,
        domain: u8,
        hash: &[u8; 32],
        excluded: &BTreeSet<RecordRef>,
    ) -> MemoryResult<Vec<RecordRef>> {
        let mut prefix = Vec::with_capacity(33);
        prefix.push(domain);
        prefix.extend_from_slice(hash);
        let mut upper = prefix.clone();
        upper.push(0xff);
        let mut records = Vec::new();
        for item in self.lexical_postings.range(prefix.clone()..upper) {
            let (key, _) = item.map_err(storage_error)?;
            if key.len() != prefix.len() + 17 {
                return Err(MemoryError::Corrupt("invalid lexical posting key".into()));
            }
            let record = record_from_key(&key[prefix.len()..])?;
            if !excluded.contains(&record) {
                records.push(record);
                if records.len() == MAX_RECALL_CANDIDATES {
                    break;
                }
            }
        }
        Ok(records)
    }

    fn recallable_record(&self, record: RecordRef) -> MemoryResult<Option<RecallCitation>> {
        let (revision, scope, temporal, evidence_ids, text, single_evidence) = match record {
            RecordRef::Evidence(id) => {
                let Some(ev) = self.inspect_evidence(id)? else { return Ok(None); };
                if ev.availability.state != RecordState::Active
                    || ev.header.class == EvidenceClass::AssistantUtterance
                {
                    return Ok(None);
                }
                let Some(text) = ev.text else { return Ok(None); };
                (
                    ev.availability.revision,
                    ev.header.scope,
                    ev.header.temporal,
                    vec![id],
                    text,
                    Some(RecallEvidenceCitation {
                        id,
                        revision: ev.availability.revision,
                        class: ev.header.class,
                        lifecycle: ev.header.lifecycle,
                        artifact: self.artifact_provenance_for_evidence(id)?,
                    }),
                )
            }
            RecordRef::Claim(id) => {
                let Some(cl) = self.inspect_claim_at(id, None)? else { return Ok(None); };
                if cl.header.state != RecordState::Active { return Ok(None); }
                let Some(text) = cl.proposition else { return Ok(None); };
                (cl.header.revision, cl.header.scope, cl.header.temporal, cl.header.evidence_ids, text, None)
            }
            RecordRef::Entity(id) => {
                let Some(ent) = self.inspect_entity_at(id, None)? else { return Ok(None); };
                if ent.header.state != RecordState::Active { return Ok(None); }
                let Some(text) = ent.canonical_name else { return Ok(None); };
                (ent.header.revision, ent.header.scope, ent.header.temporal, ent.header.evidence_ids, text, None)
            }
            _ => return Ok(None),
        };
        let evidence = match single_evidence {
            Some(c) => vec![c],
            None => match self.recall_evidence_truth(&evidence_ids)? {
                Some(ev) => ev,
                None => return Ok(None),
            },
        };
        Ok(Some(RecallCitation {
            record,
            revision,
            scope,
            temporal,
            evidence_ids,
            evidence,
            text,
            exact_match: false,
            matched_term_count: 0,
        }))
    }

    fn recall_evidence_truth(
        &self,
        evidence_ids: &[EvidenceId],
    ) -> MemoryResult<Option<Vec<RecallEvidenceCitation>>> {
        let mut citations = Vec::with_capacity(evidence_ids.len());
        for id in evidence_ids {
            let Some(evidence) = self.inspect_evidence(*id)? else {
                return Ok(None);
            };
            if evidence.availability.state != RecordState::Active
                || evidence.text.is_none()
                || evidence.header.class == EvidenceClass::AssistantUtterance
            {
                return Ok(None);
            }
            citations.push(RecallEvidenceCitation {
                id: *id,
                revision: evidence.availability.revision,
                class: evidence.header.class,
                lifecycle: evidence.header.lifecycle,
                artifact: self.artifact_provenance_for_evidence(*id)?,
            });
        }
        Ok(Some(citations))
    }

    fn build_purge_preview_at(
        &self,
        target: RecordRef,
        issued_at_ms: i64,
        expires_at_ms: i64,
    ) -> MemoryResult<PurgePreview> {
        let meta = self.head_meta(target)?;
        if meta.state == RecordState::Purged {
            return Err(MemoryError::InvalidInput(
                "record payload was already purged".into(),
            ));
        }
        let invalidations = self.dependency_closure(target, true)?;
        let mut payloads_to_make_unavailable = 0_u32;
        for record in std::iter::once(target).chain(invalidations.iter().map(|d| d.record)) {
            if self
                .payloads
                .get(payload_key(record))
                .map_err(storage_error)?
                .is_some()
            {
                payloads_to_make_unavailable = payloads_to_make_unavailable
                    .checked_add(1)
                    .ok_or_else(|| MemoryError::InvalidInput("too many purge payloads".into()))?;
            }
        }
        #[derive(Serialize)]
        struct PurgeTokenInput<'a> {
            era_id: EraId,
            target: RecordRef,
            expected_revision: u64,
            payloads_to_make_unavailable: u32,
            issued_at_ms: i64,
            expires_at_ms: i64,
            invalidations: &'a [PurgeDependency],
        }
        let token = self.index_hash(
            0x04,
            &encode(&PurgeTokenInput {
                era_id: self.era_id,
                target,
                expected_revision: meta.revision,
                payloads_to_make_unavailable,
                issued_at_ms,
                expires_at_ms,
                invalidations: &invalidations,
            })?,
        );
        Ok(PurgePreview {
            target,
            expected_revision: meta.revision,
            payloads_to_make_unavailable,
            invalidations,
            issued_at_ms,
            expires_at_ms,
            token,
        })
    }

    fn dependency_closure(
        &self,
        target: RecordRef,
        include_inactive: bool,
    ) -> MemoryResult<Vec<PurgeDependency>> {
        let mut seen = BTreeSet::from([target]);
        let mut queue = VecDeque::from([target]);
        let mut dependencies = Vec::new();
        while let Some(source) = queue.pop_front() {
            let mut prefix = Vec::with_capacity(18);
            prefix.push(IDX_DEPENDENCY);
            prefix.extend_from_slice(&record_key(source));
            let mut upper = prefix.clone();
            upper.push(0xff);
            for item in self.indexes.range(prefix.clone()..upper) {
                let (key, _) = item.map_err(storage_error)?;
                if key.len() != prefix.len() + 17 {
                    return Err(MemoryError::Corrupt("invalid dependency key".into()));
                }
                let dependent = record_from_key(&key[prefix.len()..])?;
                if !seen.insert(dependent) {
                    continue;
                }
                let meta = self.head_meta(dependent)?;
                // Always traverse historical edges so purge reaches every non-purged descendant.
                queue.push_back(dependent);
                if meta.state == RecordState::Active
                    || (include_inactive && meta.state != RecordState::Purged)
                {
                    dependencies.push(PurgeDependency {
                        record: dependent,
                        expected_revision: meta.revision,
                    });
                }
            }
        }
        dependencies.sort_by_key(|entry| entry.record);
        Ok(dependencies)
    }

    fn invalidate_dependencies(
        &self,
        batch: &mut fjall::Batch,
        dependencies: &[PurgeDependency],
        operation_id: OperationId,
        recorded_at_ms: i64,
    ) -> MemoryResult<Vec<RecordRevision>> {
        let mut invalidated = Vec::with_capacity(dependencies.len());
        for dependency in dependencies {
            let revision = self.append_state_revision(
                batch,
                dependency.record,
                dependency.expected_revision,
                RecordState::Unsupported,
                operation_id,
                recorded_at_ms,
            )?;
            self.remove_lexical_document(batch, dependency.record)?;
            invalidated.push(revision);
        }
        Ok(invalidated)
    }

    fn append_state_revision(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        expected_revision: u64,
        state: RecordState,
        operation_id: OperationId,
        recorded_at_ms: i64,
    ) -> MemoryResult<RecordRevision> {
        let meta = self.head_meta(record)?;
        if meta.revision != expected_revision {
            return Err(MemoryError::RevisionConflict {
                expected: expected_revision,
                actual: meta.revision,
            });
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| MemoryError::Corrupt("revision counter overflow".into()))?;
        let new_head = Some(HeadMeta {
            scope: meta.scope,
            state,
            revision,
        });
        let head_ref = new_head.as_ref();

        macro_rules! put_artifact_avail {
            ($id:expr) => {
                self.put_rev(
                    batch,
                    record,
                    revision,
                    &ArtifactAvailabilityRevision {
                        id: $id,
                        revision,
                        state,
                        recorded_at_ms,
                        operation_id,
                    },
                    head_ref,
                )?
            };
        }
        macro_rules! bump_structural {
            ($ty:ty) => {{
                let mut next: $ty = self.get_rev(record, expected_revision)?.ok_or(MemoryError::NotFound(record))?;
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next, head_ref)?;
            }};
        }

        match record {
            RecordRef::Evidence(id) => put_artifact_avail!(id),
            RecordRef::ArtifactCollection(id) => put_artifact_avail!(id),
            RecordRef::ArtifactSnapshot(id) => put_artifact_avail!(id),
            RecordRef::ArtifactPassage(id) => put_artifact_avail!(id),
            RecordRef::Claim(_) => bump_structural!(ClaimRevisionHeader),
            RecordRef::Entity(_) => bump_structural!(EntityRevisionHeader),
            RecordRef::SemanticRelation(_) => bump_structural!(SemanticRelationRevisionHeader),
            RecordRef::ProposalReview(_) => bump_structural!(ProposalReviewCaseHeader),
            RecordRef::Proposal(id) => {
                let mut next: ProposalRevisionHeader = self
                    .get_rev(record, expected_revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                if next.status == ProposalStatus::PendingReview {
                    batch.remove(&self.indexes, index_id_key(IDX_PENDING_PROPOSALS, id.0));
                }
                if proposal_status_awaits_adjudication(next.status) {
                    batch.remove(&self.indexes, index_id_key(IDX_AWAITING_ADJUDICATION, id.0));
                }
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                if state == RecordState::Unsupported {
                    next.status = ProposalStatus::Stale;
                } else if state == RecordState::Retracted {
                    next.status = ProposalStatus::Rejected;
                }
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next, head_ref)?;
            }
        }
        Ok(RecordRevision {
            record,
            revision,
            state,
        })
    }

    fn check_evidence_pin(&self, pin: EvidenceRevisionPin, scope: &Scope) -> MemoryResult<Option<bool>> {
        match get_decoded::<HeadMeta>(&self.heads, record_key(RecordRef::Evidence(pin.id)))? {
            Some(m) if m.state == RecordState::Active && m.revision == pin.revision => Ok(Some(m.scope == *scope)),
            _ => Ok(None),
        }
    }

    fn pin_is_current(&self, pin: RecordRevisionPin, expected_scope: Option<&Scope>) -> MemoryResult<bool> {
        match get_decoded::<HeadMeta>(&self.heads, record_key(pin.record))? {
            Some(m) => Ok(m.state == RecordState::Active
                && m.revision == pin.revision
                && expected_scope.is_none_or(|s| m.scope == *s)),
            None => Ok(false),
        }
    }

    fn proposal_evidence_classes(
        &self,
        pins: &[EvidenceRevisionPin],
        scope: &Scope,
    ) -> MemoryResult<BTreeMap<EvidenceId, EvidenceClass>> {
        let mut classes = BTreeMap::new();
        for pin in pins {
            let evidence = self
                .inspect_evidence(pin.id)?
                .ok_or_else(|| MemoryError::InvalidInput(format!("evidence {} is unavailable", pin.id)))?;
            if evidence.header.scope != *scope
                || evidence.availability.state != RecordState::Active
                || evidence.availability.revision != pin.revision
            {
                return Err(MemoryError::InvalidInput(format!(
                    "evidence {} is unavailable",
                    pin.id
                )));
            }
            classes.insert(pin.id, evidence.header.class);
        }
        Ok(classes)
    }
}

fn is_user_claim_domain(domain: ClaimDomain) -> bool {
    matches!(
        domain,
        ClaimDomain::UserProfile
            | ClaimDomain::UserPreference
            | ClaimDomain::UserNote
            | ClaimDomain::SessionContext
    )
}

fn allowed_finding_pins(proposal: &ProposalRecord, recall_case: &RecallCase) -> BTreeSet<RecordRevisionPin> {
    proposal
        .source_evidence
        .iter()
        .map(|pin| RecordRevisionPin {
            record: RecordRef::Evidence(pin.id),
            revision: pin.revision,
        })
        .chain(recall_case.candidates.iter().map(|c| RecordRevisionPin {
            record: c.record,
            revision: c.revision,
        }))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposalDraftKind {
    Claim,
    Entity,
    Relation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SemanticEndpointKind {
    Evidence,
    Claim,
    Entity,
}

fn proposal_endpoint_kind(
    endpoint: ProposalEndpoint,
    drafts: &BTreeMap<ProposalDraftId, ProposalDraftKind>,
) -> MemoryResult<SemanticEndpointKind> {
    match endpoint {
        ProposalEndpoint::Existing(pin) => match pin.record {
            RecordRef::Evidence(_) => Ok(SemanticEndpointKind::Evidence),
            RecordRef::Claim(_) => Ok(SemanticEndpointKind::Claim),
            RecordRef::Entity(_) => Ok(SemanticEndpointKind::Entity),
            _ => Err(MemoryError::InvalidInput(
                "relation endpoints must be evidence, claims, or entities".into(),
            )),
        },
        ProposalEndpoint::Draft(id) => match drafts.get(&id) {
            Some(ProposalDraftKind::Claim) => Ok(SemanticEndpointKind::Claim),
            Some(ProposalDraftKind::Entity) => Ok(SemanticEndpointKind::Entity),
            _ => Err(MemoryError::InvalidInput(
                "relation draft endpoints must resolve to a claim or entity".into(),
            )),
        },
    }
}

fn validate_relation_endpoint_kinds(
    kind: RelationKind,
    from: SemanticEndpointKind,
    to: SemanticEndpointKind,
) -> MemoryResult<()> {
    use SemanticEndpointKind::*;
    let valid = match kind {
        RelationKind::Supports | RelationKind::Contradicts => {
            matches!(from, Evidence | Claim) && to == Claim
        }
        RelationKind::Supersedes => matches!((from, to), (Claim, Claim) | (Entity, Entity)),
        RelationKind::About => {
            matches!((from, to), (Entity, Evidence | Claim) | (Evidence | Claim, Entity))
        }
        RelationKind::RefersTo => to == Entity,
        RelationKind::DerivedFrom => matches!(from, Claim | Entity),
        RelationKind::CanonicalizesTo => from == Entity && to == Entity,
    };
    if valid {
        Ok(())
    } else if kind == RelationKind::Supersedes {
        Err(MemoryError::InvalidInput(
            "Supersedes requires same-kind claim or entity endpoints".into(),
        ))
    } else {
        Err(MemoryError::InvalidInput(format!(
            "{kind:?} relation endpoints do not match the relation kind"
        )))
    }
}

fn next_proposal_status(
    current: &ProposalRevisionHeader,
    status: ProposalStatus,
    operation_id: OperationId,
    recorded_at_ms: i64,
) -> MemoryResult<(ProposalRevisionHeader, ProposalReceipt)> {
    let revision = current
        .revision
        .checked_add(1)
        .ok_or_else(|| MemoryError::Corrupt("proposal revision overflow".into()))?;
    let mut next = current.clone();
    next.revision = revision;
    next.previous_revision = Some(current.revision);
    next.status = status;
    next.recorded_at_ms = recorded_at_ms;
    next.operation_id = operation_id;
    let receipt = proposal_receipt(&next);
    Ok((next, receipt))
}

fn resolve_proposal_endpoint(
    endpoint: ProposalEndpoint,
    drafts: &BTreeMap<ProposalDraftId, AppliedRecord>,
) -> MemoryResult<RecordRef> {
    match endpoint {
        ProposalEndpoint::Existing(pin) => Ok(pin.record),
        ProposalEndpoint::Draft(id) => drafts
            .get(&id)
            .copied()
            .map(AppliedRecord::as_record_ref)
            .ok_or_else(|| MemoryError::InvalidInput("unresolved proposal draft endpoint".into())),
    }
}

fn proposal_receipt(header: &ProposalRevisionHeader) -> ProposalReceipt {
    ProposalReceipt {
        id: header.id,
        revision: header.revision,
        status: header.status,
    }
}

fn proposal_status_awaits_adjudication(status: ProposalStatus) -> bool {
    matches!(
        status,
        ProposalStatus::ReviewedApprove
            | ProposalStatus::ReviewedReject
            | ProposalStatus::NeedsUser
    )
}

fn normalize_evidence_ids(
    evidence_ids: &mut Vec<EvidenceId>,
    source_ids: &BTreeSet<EvidenceId>,
) -> MemoryResult<()> {
    evidence_ids.sort();
    evidence_ids.dedup();
    if evidence_ids.is_empty() || evidence_ids.len() > MAX_EVIDENCE_SOURCES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposed semantic record requires 1..={MAX_EVIDENCE_SOURCES} sources"
        )));
    }
    if evidence_ids.iter().any(|id| !source_ids.contains(id)) {
        return Err(MemoryError::InvalidInput(
            "every proposed evidence ID must have an exact source pin".into(),
        ));
    }
    Ok(())
}

fn normalize_proposal_bundle(mut input: NewProposalBundle) -> MemoryResult<NewProposalBundle> {
    input.source_evidence.sort();
    input.source_evidence.dedup();
    if input.source_evidence.is_empty() || input.source_evidence.len() > MAX_EVIDENCE_SOURCES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposal must pin 1..={MAX_EVIDENCE_SOURCES} evidence sources"
        )));
    }
    if input.changes.is_empty() || input.changes.len() > MAX_PROPOSAL_CHANGES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposal must contain 1..={MAX_PROPOSAL_CHANGES} changes"
        )));
    }
    let source_ids: BTreeSet<_> = input.source_evidence.iter().map(|p| p.id).collect();
    let mut draft_kinds = BTreeMap::new();
    let mut mutation_targets = BTreeSet::new();
    let mut endpoint_records = BTreeSet::new();
    let mut proposal_dependencies: BTreeSet<_> = source_ids.iter().copied().map(RecordRef::Evidence).collect();
    let mut total_aliases = 0_usize;
    let mut edge_count = 0_usize;

    // Pass 1: normalize strings/IDs, collect draft kinds, mutation targets, endpoints, and count edges.
    for change in &mut input.changes {
        let draft = match change {
            ProposalChange::CreateClaim {
                draft_id,
                temporal,
                proposition,
                evidence_ids,
                ..
            } => {
                temporal.validate()?;
                *proposition = validate_bounded_text(std::mem::take(proposition), "claim proposition", MAX_TEXT_BYTES, true)?;
                normalize_evidence_ids(evidence_ids, &source_ids)?;
                edge_count += evidence_ids.len();
                Some((*draft_id, ProposalDraftKind::Claim))
            }
            ProposalChange::CreateEntity {
                draft_id,
                temporal,
                canonical_name,
                aliases,
                evidence_ids,
                ..
            } => {
                temporal.validate()?;
                *canonical_name = validate_bounded_text(
                    std::mem::take(canonical_name),
                    "entity canonical name",
                    MAX_TEXT_BYTES,
                    true,
                )?;
                if aliases.len() > MAX_ENTITY_ALIASES {
                    return Err(MemoryError::InvalidInput(format!(
                        "an entity cannot have more than {MAX_ENTITY_ALIASES} aliases"
                    )));
                }
                for alias in aliases.iter_mut() {
                    *alias = validate_bounded_text(std::mem::take(alias), "entity alias", MAX_TEXT_BYTES, true)?;
                }
                aliases.sort();
                aliases.dedup();
                total_aliases = total_aliases
                    .checked_add(aliases.len())
                    .filter(|n| *n <= MAX_PROPOSAL_ALIASES)
                    .ok_or_else(|| {
                        MemoryError::InvalidInput(format!(
                            "proposal cannot contain more than {MAX_PROPOSAL_ALIASES} total aliases"
                        ))
                    })?;
                normalize_evidence_ids(evidence_ids, &source_ids)?;
                edge_count += evidence_ids.len();
                Some((*draft_id, ProposalDraftKind::Entity))
            }
            ProposalChange::CreateRelation {
                draft_id,
                from,
                to,
                evidence_ids,
                qualifier,
                ..
            } => {
                if from == to {
                    return Err(MemoryError::InvalidInput(
                        "a proposed relation requires distinct endpoints".into(),
                    ));
                }
                if let Some(value) = qualifier.take() {
                    *qualifier = Some(validate_bounded_text(value, "relation qualifier", MAX_TEXT_BYTES, true)?);
                }
                for ep in [&*from, &*to] {
                    if let ProposalEndpoint::Existing(pin) = ep {
                        endpoint_records.insert(pin.record);
                        proposal_dependencies.insert(pin.record);
                    }
                }
                normalize_evidence_ids(evidence_ids, &source_ids)?;
                edge_count += evidence_ids.len() + 2;
                Some((*draft_id, ProposalDraftKind::Relation))
            }
            ProposalChange::Retract { target } => {
                if !mutation_targets.insert(target.record) {
                    return Err(MemoryError::InvalidInput(
                        "a proposal cannot mutate one target more than once".into(),
                    ));
                }
                proposal_dependencies.insert(target.record);
                None
            }
            ProposalChange::Supersede { target, .. } => {
                if !mutation_targets.insert(target.record) {
                    return Err(MemoryError::InvalidInput(
                        "a proposal cannot mutate one target more than once".into(),
                    ));
                }
                proposal_dependencies.insert(target.record);
                edge_count += input.source_evidence.len() + 2;
                None
            }
        };
        if let Some((draft_id, kind)) = draft {
            if draft_kinds.insert(draft_id, kind).is_some() {
                return Err(MemoryError::InvalidInput(
                    "proposal draft IDs must be unique".into(),
                ));
            }
        }
    }

    // Pass 2: cross-change reference checks and global budgets.
    if edge_count + proposal_dependencies.len() > MAX_PROPOSAL_DEPENDENCY_EDGES {
        return Err(MemoryError::InvalidInput(format!(
            "proposal cannot create more than {MAX_PROPOSAL_DEPENDENCY_EDGES} dependency edges"
        )));
    }
    if mutation_targets
        .iter()
        .any(|r| matches!(r, RecordRef::Evidence(id) if source_ids.contains(id)))
    {
        return Err(MemoryError::InvalidInput(
            "a proposal cannot mutate one of its own evidence sources".into(),
        ));
    }
    if mutation_targets.iter().any(|r| endpoint_records.contains(r)) {
        return Err(MemoryError::InvalidInput(
            "a proposal cannot mutate an endpoint it also activates".into(),
        ));
    }
    for change in &input.changes {
        match change {
            ProposalChange::CreateRelation { from, to, kind, .. } => {
                let from_kind = proposal_endpoint_kind(*from, &draft_kinds)?;
                let to_kind = proposal_endpoint_kind(*to, &draft_kinds)?;
                validate_relation_endpoint_kinds(*kind, from_kind, to_kind)?;
            }
            ProposalChange::Retract { target }
                if matches!(
                    target.record,
                    RecordRef::Proposal(_) | RecordRef::ProposalReview(_)
                ) =>
            {
                return Err(MemoryError::InvalidInput(
                    "proposal bundles cannot target proposal workflow records".into(),
                ));
            }
            ProposalChange::Supersede {
                target,
                replacement,
            } if !matches!(
                (target.record, draft_kinds.get(replacement)),
                (RecordRef::Claim(_), Some(ProposalDraftKind::Claim))
                    | (RecordRef::Entity(_), Some(ProposalDraftKind::Entity))
            ) =>
            {
                return Err(MemoryError::InvalidInput(
                    "supersession replacement must be a same-kind claim or entity draft".into(),
                ));
            }
            _ => {}
        }
    }
    if encode(&input)?.len() > MAX_PROPOSAL_ENCODED_BYTES {
        return Err(MemoryError::InvalidInput(format!(
            "proposal bundle exceeds {MAX_PROPOSAL_ENCODED_BYTES} encoded bytes"
        )));
    }
    Ok(input)
}

fn proposal_existing_pins(changes: &[ProposalChange]) -> Vec<RecordRevisionPin> {
    let mut pins = BTreeSet::new();
    for change in changes {
        match change {
            ProposalChange::CreateRelation { from, to, .. } => {
                for ep in [from, to] {
                    if let ProposalEndpoint::Existing(pin) = ep {
                        pins.insert(*pin);
                    }
                }
            }
            ProposalChange::Retract { target } | ProposalChange::Supersede { target, .. } => {
                pins.insert(*target);
            }
            ProposalChange::CreateClaim { .. } | ProposalChange::CreateEntity { .. } => {}
        }
    }
    pins.into_iter().collect()
}

fn normalize_review(input: &mut NewProposalReview) -> MemoryResult<()> {
    if input.findings.len() > MAX_REVIEW_FINDINGS {
        return Err(MemoryError::InvalidInput(format!(
            "a proposal review cannot contain more than {MAX_REVIEW_FINDINGS} findings"
        )));
    }
    for finding in &mut input.findings {
        finding.pins.sort();
        finding.pins.dedup();
        if finding.pins.len() > MAX_REVIEW_PINS_PER_FINDING {
            return Err(MemoryError::InvalidInput(format!(
                "a review finding cannot pin more than {MAX_REVIEW_PINS_PER_FINDING} records"
            )));
        }
    }
    Ok(())
}

fn validate_bounded_text(
    text: String,
    field: &str,
    max_bytes: usize,
    trim: bool,
) -> MemoryResult<String> {
    let text = if trim { text.trim().to_owned() } else { text };
    if text.trim().is_empty() {
        return Err(MemoryError::InvalidInput(format!("{field} cannot be empty")));
    }
    if text.len() > max_bytes {
        return Err(MemoryError::InvalidInput(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    Ok(text)
}

fn require_artifact_actor(actor: Actor) -> MemoryResult<()> {
    matches!(actor, Actor::User | Actor::System | Actor::Operator)
        .then_some(())
        .ok_or(MemoryError::Unauthorized)
}

fn require_active_revision(meta: &HeadMeta, expected_revision: u64) -> MemoryResult<()> {
    if meta.revision != expected_revision {
        return Err(MemoryError::RevisionConflict {
            expected: expected_revision,
            actual: meta.revision,
        });
    }
    if meta.state != RecordState::Active {
        return Err(MemoryError::InvalidInput(
            "artifact parent is not active".into(),
        ));
    }
    Ok(())
}

fn validate_artifact_passage_batch(input: &mut NewArtifactPassageBatch) -> MemoryResult<()> {
    if input.passages.is_empty() || input.passages.len() > MAX_ARTIFACT_PASSAGE_BATCH {
        return Err(MemoryError::InvalidInput(format!(
            "artifact passage batch must contain 1..={MAX_ARTIFACT_PASSAGE_BATCH} passages"
        )));
    }
    let mut aggregate = 0_usize;
    let mut previous_ordinal = None;
    for passage in &mut input.passages {
        passage.text = validate_bounded_text(
            std::mem::take(&mut passage.text),
            "artifact passage text",
            MAX_TEXT_BYTES,
            false,
        )?;
        aggregate = aggregate
            .checked_add(passage.text.len())
            .filter(|n| *n <= MAX_ARTIFACT_PASSAGE_BATCH_BYTES)
            .ok_or_else(|| {
                MemoryError::InvalidInput(format!(
                    "artifact passage batch exceeds {MAX_ARTIFACT_PASSAGE_BATCH_BYTES} text bytes"
                ))
            })?;
        if previous_ordinal.is_some_and(|o| o >= passage.locator.ordinal) {
            return Err(MemoryError::InvalidInput(
                "artifact passage locators must have strictly increasing ordinals".into(),
            ));
        }
        previous_ordinal = Some(passage.locator.ordinal);
        for (range, field) in [
            (passage.locator.byte_range, "artifact byte range"),
            (passage.locator.page_range, "artifact page range"),
            (passage.locator.time_range_ms, "artifact time range"),
        ] {
            if let Some(r) = range {
                if r.start >= r.end_exclusive {
                    return Err(MemoryError::InvalidInput(format!(
                        "{field} must be a non-empty [start, end) range"
                    )));
                }
            }
        }
        if tokenize(&passage.text, true).len() > MAX_INDEX_TERMS_PER_RECORD {
            return Err(MemoryError::InvalidInput(format!(
                "indexed text exceeds {MAX_INDEX_TERMS_PER_RECORD} terms"
            )));
        }
    }
    Ok(())
}

fn validate_evidence_capture(
    actor: Actor,
    class: EvidenceClass,
    lifecycle: &EvidenceLifecycle,
) -> MemoryResult<()> {
    if matches!(
        class,
        EvidenceClass::ArtifactSnapshot | EvidenceClass::ArtifactPassage
    ) {
        return Err(MemoryError::InvalidInput(
            "artifact evidence must be created through the first-class artifact API".into(),
        ));
    }
    let authorized = match class {
        EvidenceClass::UserAssertion | EvidenceClass::UserCorrection => actor == Actor::User,
        EvidenceClass::ImportedSource => matches!(actor, Actor::User | Actor::System | Actor::Operator),
        EvidenceClass::ToolObservation
        | EvidenceClass::ActionOutcome
        | EvidenceClass::SystemObservation
        | EvidenceClass::AssistantCommitment => matches!(actor, Actor::System | Actor::Operator),
        EvidenceClass::AssistantUtterance => matches!(actor, Actor::Assistant | Actor::System | Actor::Operator),
        EvidenceClass::ArtifactSnapshot | EvidenceClass::ArtifactPassage => unreachable!(),
    };
    if !authorized {
        return Err(MemoryError::Unauthorized);
    }
    if let EvidenceLifecycle::TerminalTurn { source_event_id, .. } = lifecycle {
        if source_event_id.is_empty() || source_event_id.len() > MAX_SOURCE_EVENT_ID_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "terminal source event ID must contain 1..={MAX_SOURCE_EVENT_ID_BYTES} bytes"
            )));
        }
    }
    let lifecycle_valid = match class {
        EvidenceClass::AssistantCommitment => matches!(
            lifecycle,
            EvidenceLifecycle::TerminalTurn {
                status: TerminalTurnStatus::Completed,
                ..
            }
        ),
        EvidenceClass::ToolObservation
        | EvidenceClass::ActionOutcome
        | EvidenceClass::AssistantUtterance => {
            matches!(lifecycle, EvidenceLifecycle::Direct | EvidenceLifecycle::TerminalTurn { .. })
        }
        _ => matches!(lifecycle, EvidenceLifecycle::Direct),
    };
    if !lifecycle_valid {
        return Err(MemoryError::InvalidInput(
            "evidence class is incompatible with its capture lifecycle".into(),
        ));
    }
    Ok(())
}

fn source_is_admissible(class: EvidenceClass, domain: ClaimDomain) -> bool {
    use ClaimDomain::*;
    match class {
        EvidenceClass::UserAssertion => matches!(domain, UserProfile | UserPreference | UserNote | SessionContext),
        EvidenceClass::UserCorrection => matches!(
            domain,
            UserProfile | UserPreference | UserNote | ExternalFact | WorkspaceFact | SessionContext
        ),
        EvidenceClass::ImportedSource => matches!(domain, ExternalFact | WorkspaceFact | ArtifactContent),
        EvidenceClass::ToolObservation | EvidenceClass::ActionOutcome => {
            matches!(domain, ExternalFact | WorkspaceFact | SessionContext | SystemFact)
        }
        EvidenceClass::AssistantCommitment => domain == AssistantCommitment,
        EvidenceClass::AssistantUtterance => false,
        EvidenceClass::SystemObservation => matches!(domain, SessionContext | SystemFact),
        EvidenceClass::ArtifactSnapshot | EvidenceClass::ArtifactPassage => {
            matches!(domain, ArtifactContent | ExternalFact | WorkspaceFact)
        }
    }
}

fn encode<T: Serialize>(value: &T) -> MemoryResult<Vec<u8>> {
    Ok(serde_json::to_vec(value)?)
}

fn decode<T: DeserializeOwned>(value: &[u8]) -> MemoryResult<T> {
    Ok(serde_json::from_slice(value)?)
}

fn get_decoded<T: DeserializeOwned>(
    partition: &PartitionHandle,
    key: impl AsRef<[u8]>,
) -> MemoryResult<Option<T>> {
    partition
        .get(key.as_ref())
        .map_err(storage_error)?
        .map(|v| decode(&v))
        .transpose()
}

fn get_payload(partition: &PartitionHandle, record: RecordRef) -> MemoryResult<Option<String>> {
    partition
        .get(payload_key(record))
        .map_err(storage_error)?
        .map(|v| String::from_utf8(v.to_vec()).map_err(|e| MemoryError::Corrupt(e.to_string())))
        .transpose()
}

fn storage_error(error: fjall::Error) -> MemoryError {
    MemoryError::Storage(error.to_string())
}

fn commit(batch: fjall::Batch) -> MemoryResult<()> {
    batch.commit().map_err(storage_error)
}

fn id_key(id: Ulid) -> [u8; 16] {
    id.0.to_be_bytes()
}

fn index_id_key(tag: u8, id: Ulid) -> [u8; 17] {
    let mut key = [0_u8; 17];
    key[0] = tag;
    key[1..].copy_from_slice(&id_key(id));
    key
}

fn ulid_from_id_key(key: &[u8]) -> MemoryResult<Ulid> {
    let bytes: [u8; 16] = key
        .try_into()
        .map_err(|_| MemoryError::Corrupt("invalid native ID key".into()))?;
    Ok(Ulid(u128::from_be_bytes(bytes)))
}

fn record_rev_key(record: RecordRef, revision: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(25);
    key.extend_from_slice(&record_key(record));
    key.extend_from_slice(&revision.to_be_bytes());
    key
}

fn artifact_passage_ordinal_key(snapshot_id: ArtifactSnapshotId, ordinal: u32) -> [u8; 21] {
    let mut key = [0_u8; 21];
    key[0] = IDX_ARTIFACT_PASSAGE_ORDINALS;
    key[1..17].copy_from_slice(&id_key(snapshot_id.0));
    key[17..].copy_from_slice(&ordinal.to_be_bytes());
    key
}

fn lexical_doc_key(record: RecordRef) -> Vec<u8> {
    let mut key = Vec::with_capacity(18);
    key.push(IDX_LEXICAL_DOCS);
    key.extend_from_slice(&record_key(record));
    key
}

fn record_key(record: RecordRef) -> Vec<u8> {
    let (tag, id) = match record {
        RecordRef::Evidence(id) => (0x01, id.0),
        RecordRef::Claim(id) => (0x02, id.0),
        RecordRef::SemanticRelation(id) => (0x03, id.0),
        RecordRef::Entity(id) => (0x04, id.0),
        RecordRef::Proposal(id) => (0x05, id.0),
        RecordRef::ProposalReview(id) => (0x06, id.0),
        RecordRef::ArtifactCollection(id) => (0x07, id.0),
        RecordRef::ArtifactSnapshot(id) => (0x08, id.0),
        RecordRef::ArtifactPassage(id) => (0x09, id.0),
    };
    let mut key = Vec::with_capacity(17);
    key.push(tag);
    key.extend_from_slice(&id_key(id));
    key
}

fn record_from_key(key: &[u8]) -> MemoryResult<RecordRef> {
    if key.len() != 17 {
        return Err(MemoryError::Corrupt("invalid record key".into()));
    }
    let id = ulid_from_id_key(&key[1..])?;
    match key[0] {
        0x01 => Ok(RecordRef::Evidence(EvidenceId(id))),
        0x02 => Ok(RecordRef::Claim(ClaimId(id))),
        0x03 => Ok(RecordRef::SemanticRelation(RelationId(id))),
        0x04 => Ok(RecordRef::Entity(EntityId(id))),
        0x05 => Ok(RecordRef::Proposal(ProposalId(id))),
        0x06 => Ok(RecordRef::ProposalReview(ProposalReviewCaseId(id))),
        0x07 => Ok(RecordRef::ArtifactCollection(ArtifactCollectionId(id))),
        0x08 => Ok(RecordRef::ArtifactSnapshot(ArtifactSnapshotId(id))),
        0x09 => Ok(RecordRef::ArtifactPassage(ArtifactPassageId(id))),
        _ => Err(MemoryError::Corrupt("unknown record key tag".into())),
    }
}

fn payload_key(record: RecordRef) -> Vec<u8> {
    record_key(record)
}

fn dependency_key(source: RecordRef, dependent: RecordRef) -> Vec<u8> {
    let mut key = Vec::with_capacity(35);
    key.push(IDX_DEPENDENCY);
    key.extend_from_slice(&record_key(source));
    key.extend_from_slice(&record_key(dependent));
    key
}

fn posting_key(domain: u8, hash: &[u8; 32], record: RecordRef) -> Vec<u8> {
    let mut key = Vec::with_capacity(50);
    key.push(domain);
    key.extend_from_slice(hash);
    key.extend_from_slice(&record_key(record));
    key
}

fn audit_key(event: &AuditEvent) -> Vec<u8> {
    let ordered = (event.recorded_at_ms as u64) ^ (1_u64 << 63);
    let mut key = Vec::with_capacity(25);
    key.push(IDX_AUDIT);
    key.extend_from_slice(&ordered.to_be_bytes());
    key.extend_from_slice(&id_key(event.id.0));
    key
}

fn normalize_exact(input: &str) -> String {
    let mut output = String::new();
    let mut pending_space = false;
    for ch in input.chars().flat_map(char::to_lowercase) {
        if ch.is_whitespace() {
            pending_space = !output.is_empty();
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            output.push(ch);
        }
    }
    output
}

pub(crate) fn tokenize(input: &str, allow_underscore: bool) -> Vec<String> {
    let is_cjk = |c: char| {
        matches!(
            c as u32,
            0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff | 0x20000..=0x2fa1f
        )
    };
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut cjk = Vec::new();
    let flush_word = |word: &mut String, tokens: &mut Vec<String>| {
        if !word.is_empty() {
            tokens.push(std::mem::take(word).chars().take(128).collect());
        }
    };
    let flush_cjk = |cjk: &mut Vec<char>, tokens: &mut Vec<String>| {
        for ch in cjk.iter() {
            tokens.push(ch.to_string());
        }
        for pair in cjk.windows(2) {
            tokens.push(pair.iter().collect());
        }
        cjk.clear();
    };
    for ch in input.chars().flat_map(char::to_lowercase) {
        if is_cjk(ch) {
            flush_word(&mut word, &mut tokens);
            cjk.push(ch);
        } else if ch.is_alphanumeric() || (allow_underscore && ch == '_') {
            flush_cjk(&mut cjk, &mut tokens);
            word.push(ch);
        } else {
            flush_word(&mut word, &mut tokens);
            flush_cjk(&mut cjk, &mut tokens);
        }
    }
    flush_word(&mut word, &mut tokens);
    flush_cjk(&mut cjk, &mut tokens);
    tokens
}

fn load_or_create_native_metadata(
    keyspace: &Keyspace,
    indexes: &PartitionHandle,
    outer_store_era_id: &str,
    allow_initialization: bool,
) -> MemoryResult<NativeMetadata> {
    if let Some(metadata) = get_decoded(indexes, [IDX_NATIVE_METADATA])? {
        return Ok(metadata);
    }
    if !allow_initialization {
        return Err(MemoryError::Corrupt(
            "native metadata is missing from a non-pristine store".into(),
        ));
    }
    let first = Ulid::new().0.to_be_bytes();
    let second = Ulid::new().0.to_be_bytes();
    let mut digest_key = [0_u8; 32];
    digest_key[..16].copy_from_slice(&first);
    digest_key[16..].copy_from_slice(&second);
    let metadata = NativeMetadata {
        store_era_id: outer_store_era_id.to_owned(),
        digest_key,
    };
    let mut batch = keyspace.batch().durability(Some(PersistMode::SyncAll));
    batch.insert(indexes, [IDX_NATIVE_METADATA], encode(&metadata)?);
    commit(batch)?;
    Ok(metadata)
}

fn root_contains_only_outer_manifest(root: &Path) -> MemoryResult<bool> {
    let mut entries = fs::read_dir(root).map_err(MemoryError::Io)?;
    let Some(entry) = entries.next() else {
        return Ok(false);
    };
    Ok(entry.map_err(MemoryError::Io)?.file_name() == crate::store_format::STORE_MANIFEST_FILE
        && entries.next().is_none())
}

fn open_partition(keyspace: &Keyspace, name: &str) -> MemoryResult<PartitionHandle> {
    keyspace
        .open_partition(name, PartitionCreateOptions::default())
        .map_err(|error| MemoryError::Storage(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_format::{ResetPlan, ResetSafety, STORE_MANIFEST_FILE};
    use std::ops::Deref;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    struct TestDb {
        _parent: tempfile::TempDir,
        root: PathBuf,
        db: Option<MemoryDatabase>,
    }

    impl TestDb {
        fn new() -> Self {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("memory");
            let db = MemoryDatabase::create_context(&root).unwrap();
            Self { _parent: parent, root, db: Some(db) }
        }

        fn reopen(&mut self) {
            self.db.take();
            self.db = Some(MemoryDatabase::open_context(&self.root).unwrap());
        }

        fn into_arc(mut self) -> (tempfile::TempDir, Arc<MemoryDatabase>) {
            (self._parent, Arc::new(self.db.take().unwrap()))
        }

        fn ev(&self, actor: Actor, class: EvidenceClass, scope: Scope, at: i64, lifecycle: EvidenceLifecycle, text: &str) -> MemoryResult<EvidenceReceipt> {
            self.capture_evidence(
                OperationContext::new(actor),
                NewEvidence {
                    class,
                    scope,
                    temporal: TemporalFacts::observed_at(at),
                    lifecycle,
                    text: text.into(),
                },
            )
        }

        fn user_ev(&self, at_ms: i64, text: &str) -> EvidenceReceipt {
            self.ev(Actor::User, EvidenceClass::UserAssertion, Scope::Personal, at_ms, EvidenceLifecycle::Direct, text).unwrap()
        }

        fn imported(&self, text: &str) -> EvidenceReceipt {
            self.ev(Actor::System, EvidenceClass::ImportedSource, Scope::Personal, 500, EvidenceLifecycle::Direct, text).unwrap()
        }

        fn propose(&self, scope: Scope, evidence_ids: Vec<EvidenceId>, changes: Vec<ProposalChange>) -> MemoryResult<ProposalReceipt> {
            let source_evidence = evidence_ids
                .into_iter()
                .map(|id| EvidenceRevisionPin {
                    id,
                    revision: self.inspect_evidence(id).unwrap().unwrap().availability.revision,
                })
                .collect();
            self.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle { source_job_id: ProposalSourceJobId::new(), scope, source_evidence, changes },
            )
        }

        fn propose_and_accept(&self, scope: Scope, evidence_ids: Vec<EvidenceId>, changes: Vec<ProposalChange>) -> ProposalAdjudicationReceipt {
            let case = self.recall_case_for_scope("test proposal recall case", scope.clone());
            let prop = self.propose(scope, evidence_ids, changes).unwrap();
            let review = self.approve(&prop, &case);
            self.accept_op(OperationContext::new(Actor::Operator), prop.id, review.proposal.revision, &review, review.review_revision).unwrap()
        }

        fn claim(&self, at_ms: i64, proposition: &str, evidence_ids: Vec<EvidenceId>) -> ClaimReceipt {
            let draft_id = ProposalDraftId::new();
            let applied = self.propose_and_accept(
                Scope::Personal,
                evidence_ids.clone(),
                vec![ProposalChange::CreateClaim {
                    draft_id,
                    domain: ClaimDomain::ExternalFact,
                    temporal: TemporalFacts::observed_at(at_ms),
                    proposition: proposition.into(),
                    evidence_ids,
                }],
            );
            let AppliedRecord::Claim(id) = applied.draft_mappings[0].record else { panic!() };
            ClaimReceipt { id, revision: 1, state: RecordState::Active }
        }

        fn relation(&self, from: RecordRef, to: RecordRef, kind: RelationKind, evidence_ids: Vec<EvidenceId>, qualifier: Option<&str>) -> RelationReceipt {
            let draft_id = ProposalDraftId::new();
            let from_rev = self.head_meta(from).unwrap().revision;
            let to_rev = self.head_meta(to).unwrap().revision;
            let applied = self.propose_and_accept(
                Scope::Personal,
                evidence_ids.clone(),
                vec![ProposalChange::CreateRelation {
                    draft_id,
                    from: ProposalEndpoint::Existing(RecordRevisionPin { record: from, revision: from_rev }),
                    to: ProposalEndpoint::Existing(RecordRevisionPin { record: to, revision: to_rev }),
                    kind,
                    evidence_ids,
                    qualifier: qualifier.map(str::to_owned),
                }],
            );
            let AppliedRecord::SemanticRelation(id) = applied.draft_mappings[0].record else { panic!() };
            RelationReceipt { id, revision: 1, state: RecordState::Active }
        }

        fn remember(&self, at_ms: i64, text: &str) -> RememberReceipt {
            self.remember_user_claim(
                OperationContext::new(Actor::User),
                RememberUserClaim {
                    domain: ClaimDomain::UserNote,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(at_ms),
                    evidence_text: text.into(),
                    proposition: text.into(),
                },
            )
            .unwrap()
        }

        fn recall_personal(&self, text: &str) -> RecallResult {
            self.recall(RecallQuery { text: text.into(), scopes: vec![Scope::Personal], valid_at_ms: None, limit: 10 }).unwrap()
        }

        fn recall_case_for_scope(&self, text: &str, scope: Scope) -> RecallCase {
            let r = self.recall(RecallQuery { text: text.into(), scopes: vec![scope], valid_at_ms: None, limit: 10 }).unwrap();
            self.inspect_recall_case(r.case_id).unwrap().unwrap()
        }

        fn recall_case_for(&self, text: &str) -> RecallCase {
            self.recall_case_for_scope(text, Scope::Personal)
        }

        fn submit_entity_proposal(&self, source: EvidenceId, name: &str) -> ProposalReceipt {
            self.propose(
                Scope::Personal,
                vec![source],
                vec![ProposalChange::CreateEntity {
                    draft_id: ProposalDraftId::new(),
                    kind: EntityKind::Concept,
                    temporal: TemporalFacts::observed_at(500),
                    canonical_name: name.into(),
                    aliases: Vec::new(),
                    evidence_ids: vec![source],
                }],
            )
            .unwrap()
        }

        fn approve(&self, proposal: &ProposalReceipt, recall_case: &RecallCase) -> ProposalReviewReceipt {
            self.review_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalReview {
                    proposal_id: proposal.id,
                    proposal_revision: proposal.revision,
                    recall_case_id: recall_case.id,
                    recall_case_revision: recall_case.revision,
                    verdict: ProposalReviewVerdict::Approve,
                    findings: Vec::new(),
                },
            )
            .unwrap()
        }

        fn accept_op(&self, op: OperationContext, proposal_id: ProposalId, expected_proposal_revision: u64, review: &ProposalReviewReceipt, expected_review_revision: u64) -> MemoryResult<ProposalAdjudicationReceipt> {
            self.adjudicate_proposal(
                op,
                ProposalAdjudication {
                    proposal_id,
                    expected_proposal_revision,
                    review_case_id: review.review_case_id,
                    expected_review_revision,
                    decision: ProposalDecision::Accept,
                    authority: AdjudicationAuthority::ExplicitOperator,
                },
            )
        }

        fn artifact_fixture(&self, bytes: Vec<u8>) -> (ArtifactCollectionReceipt, ArtifactSnapshotReceipt) {
            let col = self.create_artifact_collection(OperationContext::new(Actor::User), NewArtifactCollection { label: "  exact collection label  ".into() }).unwrap();
            let snap = self.import_artifact_snapshot(OperationContext::new(Actor::System), NewArtifactSnapshot {
                collection_id: col.id,
                expected_collection_revision: 1,
                temporal: TemporalFacts::observed_at(42),
                media_type: "application/octet-stream".into(),
                bytes,
            }).unwrap();
            (col, snap)
        }

        fn pass(&self, snapshot: ArtifactSnapshotId, ordinal: u32, text: &str) -> ArtifactPassageBatchReceipt {
            self.create_artifact_passages(OperationContext::new(Actor::System), NewArtifactPassageBatch {
                snapshot_id: snapshot,
                expected_snapshot_revision: 1,
                passages: vec![NewArtifactPassage { locator: loc(ordinal), text: text.into() }],
            }).unwrap()
        }
    }

    impl Deref for TestDb {
        type Target = MemoryDatabase;
        fn deref(&self) -> &Self::Target {
            self.db.as_ref().unwrap()
        }
    }

    fn loc(ordinal: u32) -> ArtifactLocator {
        ArtifactLocator { ordinal, byte_range: None, page_range: None, time_range_ms: None }
    }

    #[test]
    fn store_lifecycle_lease_and_internal_metadata_safety() {
        let mut t = TestDb::new();
        let first_era = t.era_id();
        t.reopen();
        assert_eq!(t.era_id(), first_era);
        assert!(t.root.join(STORE_MANIFEST_FILE).is_file());

        // Exclusive lease blocks concurrent open and ResetPlan recognizes outer manifest.
        assert!(matches!(MemoryDatabase::open_context(&t.root), Err(MemoryError::StoreFormat(StoreFormatError::Busy(_)))));
        t.db.take();
        MemoryDatabase::open_context(&t.root).unwrap();
        let safety = ResetSafety::new(None, Vec::new()).unwrap();
        let plan = ResetPlan::build(
            std::slice::from_ref(&fs::canonicalize(&t.root).unwrap()),
            context::CONTEXT_STORE_FORMAT_ID,
            UNIX_EPOCH + Duration::from_secs(1_000),
            Duration::from_secs(600),
            &safety,
        ).unwrap();
        assert_eq!(plan.targets()[0].store_era_id().as_str(), first_era.to_string());

        // Foreign, symlink, format-mismatch, and corrupted internal metadata fail closed.
        let parent = tempfile::tempdir().unwrap();
        let empty = parent.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(matches!(MemoryDatabase::open_context(&empty), Err(MemoryError::StoreFormat(_))));
        assert!(matches!(MemoryDatabase::create_context(&empty), Err(MemoryError::InvalidInput(_))));
        let wrong = parent.path().join("wrong");
        fs::create_dir(&wrong).unwrap();
        OuterStoreManifest::new("some-other-format", StoreEraId::new()).unwrap().write_new(&wrong).unwrap();
        assert!(matches!(MemoryDatabase::open_context(&wrong), Err(MemoryError::StoreFormat(StoreFormatError::FormatMismatch { .. }))));
        assert_eq!(fs::read_dir(&wrong).unwrap().count(), 1);

        // Wrong internal era id & missing internal metadata fail closed.
        t.reopen();
        t.user_ev(10, "metadata");
        t.db.take();
        let ks = Config::new(&t.root).open().unwrap();
        let indexes = open_partition(&ks, PART_INDEXES).unwrap();
        indexes.insert([IDX_NATIVE_METADATA], encode(&NativeMetadata { store_era_id: Ulid::new().to_string(), digest_key: [7; 32] }).unwrap()).unwrap();
        ks.persist(PersistMode::SyncAll).unwrap();
        drop((indexes, ks));
        assert!(matches!(MemoryDatabase::open_context(&t.root), Err(MemoryError::Corrupt(m)) if m.contains("native metadata era")));

        let ks = Config::new(&t.root).open().unwrap();
        let indexes = open_partition(&ks, PART_INDEXES).unwrap();
        indexes.remove([IDX_NATIVE_METADATA]).unwrap();
        ks.persist(PersistMode::SyncAll).unwrap();
        drop((indexes, ks));
        assert!(matches!(MemoryDatabase::open_context(&t.root), Err(MemoryError::Corrupt(m)) if m.contains("native metadata")));
    }

    #[test]
    fn operational_fingerprint_and_evidence_bounds_and_authority() {
        let mut t = TestDb::new();
        let second = TestDb::new();
        let fp = t.operational_fingerprint("domain-a", b"input").unwrap();
        assert_ne!(fp, t.operational_fingerprint("domain-b", b"input").unwrap());
        assert_ne!(fp, second.operational_fingerprint("domain-a", b"input").unwrap());
        t.reopen();
        assert_eq!(fp, t.operational_fingerprint("domain-a", b"input").unwrap());

        let exact = "  exact   bytes \n\t prefer_marker  ";
        let receipt = t.user_ev(100, exact);
        assert_eq!(t.inspect_evidence(receipt.id).unwrap().unwrap().text.as_deref(), Some(exact));
        assert!(matches!(t.ev(Actor::User, EvidenceClass::UserAssertion, Scope::Personal, 100, EvidenceLifecycle::Direct, "   \n "), Err(MemoryError::InvalidInput(m)) if m.contains("empty")));
        assert!(matches!(t.ev(Actor::User, EvidenceClass::UserAssertion, Scope::Personal, 100, EvidenceLifecycle::Direct, &"x".repeat(MAX_EVIDENCE_TEXT_BYTES + 1)), Err(MemoryError::InvalidInput(m)) if m.contains("bytes")));
        assert_eq!(t.audit_events(10).unwrap().len(), 1);

        let long: String = (0..(MAX_INDEX_TERMS_PER_RECORD + 64)).map(|i| format!("prefix_{i}")).collect::<Vec<_>>().join(" ");
        let long_r = t.user_ev(200, &long);
        let rec = t.recall_personal("prefix_0");
        assert_eq!((rec.citations[0].record, rec.citations[0].text.as_str()), (RecordRef::Evidence(long_r.id), long.as_str()));

        // Replay, operation conflict, authority, commitment lifecycle, and content-free audit.
        let op = OperationContext::new(Actor::User);
        let ev_in = NewEvidence { class: EvidenceClass::UserAssertion, scope: Scope::Personal, temporal: TemporalFacts::observed_at(100), lifecycle: EvidenceLifecycle::Direct, text: "prefer Rust".into() };
        let r1 = t.capture_evidence(op, ev_in.clone()).unwrap();
        assert_eq!(t.capture_evidence(op, ev_in).unwrap(), r1);
        assert!(matches!(t.capture_evidence(op, NewEvidence { text: "other".into(), class: EvidenceClass::UserAssertion, scope: Scope::Personal, temporal: TemporalFacts::observed_at(100), lifecycle: EvidenceLifecycle::Direct }), Err(MemoryError::InvalidInput(_))));
        assert!(matches!(t.ev(Actor::Assistant, EvidenceClass::UserAssertion, Scope::Personal, 100, EvidenceLifecycle::Direct, "forged"), Err(MemoryError::Unauthorized)));

        let sess = Scope::Session(Ulid::new());
        assert!(t.ev(Actor::Assistant, EvidenceClass::AssistantUtterance, sess.clone(), 100, EvidenceLifecycle::Direct, "utterance").is_ok());
        assert!(matches!(t.ev(Actor::System, EvidenceClass::AssistantCommitment, sess.clone(), 100, EvidenceLifecycle::Direct, "direct"), Err(MemoryError::InvalidInput(_))));
        assert!(matches!(t.ev(Actor::System, EvidenceClass::ActionOutcome, sess.clone(), 100, EvidenceLifecycle::TerminalTurn { source_event_id: "x".repeat(MAX_SOURCE_EVENT_ID_BYTES + 1), status: TerminalTurnStatus::Failed }, "x"), Err(MemoryError::InvalidInput(_))));
        assert!(t.ev(Actor::System, EvidenceClass::AssistantCommitment, sess, 200, EvidenceLifecycle::TerminalTurn { source_event_id: "018f-completed".into(), status: TerminalTurnStatus::Completed }, "I will send it").is_ok());

        let imp = t.imported("prefer Rust proposition");
        let c = t.claim(100, "prefer Rust proposition", vec![imp.id]);
        assert!(matches!(t.retract(OperationContext::new(Actor::Operator), RecordRef::Claim(c.id), 99), Err(MemoryError::RevisionConflict { expected: 99, actual: 1 })));
        let ret = t.retract(OperationContext::new(Actor::Operator), RecordRef::Claim(c.id), 1).unwrap();
        assert_eq!((ret.target.revision, ret.target.state), (2, RecordState::Retracted));
        let audit_json = serde_json::to_string(&t.audit_events(20).unwrap()).unwrap();
        assert!(!audit_json.contains("prefer Rust") && !audit_json.contains("proposition"));
    }

    #[test]
    fn begin_turn_captures_raw_evidence_but_recalls_the_pre_turn_view() {
        let t = TestDb::new();
        for i in 0..8 {
            t.ev(Actor::System, EvidenceClass::ToolObservation, Scope::Personal, 60 + i, EvidenceLifecycle::Direct, &format!("race_marker baseline {i}")).unwrap();
        }
        let (_parent, db) = t.into_arc();
        let begin_op = OperationContext::new(Actor::User);
        let db_begin = Arc::clone(&db);
        let begin = thread::spawn(move || {
            db_begin.begin_turn_recall(
                begin_op,
                NewEvidence { class: EvidenceClass::UserAssertion, scope: Scope::Personal, temporal: TemporalFacts::observed_at(100), lifecycle: EvidenceLifecycle::Direct, text: "race_marker raw current turn".into() },
                RecallQuery { text: "race_marker".into(), scopes: vec![Scope::Personal], valid_at_ms: None, limit: 100 },
            )
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !db.audit_events(usize::MAX).unwrap().iter().any(|e| e.operation_id == begin_op.id && e.action == AuditAction::EvidenceCaptured) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let db_write = Arc::clone(&db);
        let writer = thread::spawn(move || {
            db_write.remember_user_claim(OperationContext::new(Actor::User), RememberUserClaim {
                domain: ClaimDomain::UserNote,
                scope: Scope::Personal,
                temporal: TemporalFacts::observed_at(101),
                evidence_text: "race_marker CONCURRENT_WRITE".into(),
                proposition: "race_marker CONCURRENT_WRITE".into(),
            })
        });
        let result = begin.join().unwrap().unwrap();
        let concurrent = writer.join().unwrap().unwrap();
        assert!(!result.recall.citations.is_empty());
        assert!(!result.recall.citations.iter().any(|c| c.record == RecordRef::Evidence(result.evidence.id) || c.record == RecordRef::Claim(concurrent.claim.id)));
        assert_eq!(db.inspect_evidence(result.evidence.id).unwrap().unwrap().availability.state, RecordState::Active);
    }

    #[test]
    fn remember_correct_retract_relation_and_generic_inspect_preserve_cas_and_domains() {
        let t = TestDb::new();
        let op = OperationContext::new(Actor::User);
        let rem_in = RememberUserClaim {
            domain: ClaimDomain::UserNote,
            scope: Scope::Personal,
            temporal: TemporalFacts::observed_at(100),
            evidence_text: "note_marker original".into(),
            proposition: "note_marker exactly".into(),
        };
        let rem = t.remember_user_claim(op, rem_in.clone()).unwrap();
        assert_eq!(t.remember_user_claim(op, rem_in).unwrap(), rem);
        assert!(matches!(t.remember_user_claim(op, RememberUserClaim { proposition: "x".into(), ..RememberUserClaim { domain: ClaimDomain::UserNote, scope: Scope::Personal, temporal: TemporalFacts::observed_at(100), evidence_text: "x".into(), proposition: "x".into() } }), Err(MemoryError::InvalidInput(_))));
        assert!(matches!(t.remember_user_claim(OperationContext::new(Actor::User), RememberUserClaim { domain: ClaimDomain::UserNote, scope: Scope::Personal, temporal: TemporalFacts::observed_at(100), evidence_text: "  ".into(), proposition: "b".into() }), Err(MemoryError::InvalidInput(_))));

        // User cannot correct non-user domains like ExternalFact.
        let imp = t.imported("external claim");
        let ext = t.claim(100, "external claim", vec![imp.id]);
        assert!(matches!(
            t.correct_user_claim(OperationContext::new(Actor::User), CorrectUserClaim { target: ext.id, expected_revision: 1, temporal: TemporalFacts::observed_at(150), evidence_text: "c".into(), replacement_proposition: "c".into() }),
            Err(MemoryError::Unauthorized)
        ));

        let src = t.imported("dependent support");
        let dep_rel = t.relation(RecordRef::Evidence(src.id), RecordRef::Claim(rem.claim.id), RelationKind::Supports, vec![src.id], Some("support"));
        let corr = t.correct_user_claim(OperationContext::new(Actor::User), CorrectUserClaim {
            target: rem.claim.id,
            expected_revision: 1,
            temporal: TemporalFacts::observed_at(200),
            evidence_text: "correction".into(),
            replacement_proposition: "new_marker".into(),
        }).unwrap();
        assert_eq!((corr.superseded.state, corr.superseded.revision, corr.invalidated.len()), (RecordState::Superseded, 2, 3));
        assert_eq!(t.inspect_semantic_relation_at(dep_rel.id, None).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert_eq!(t.inspect_semantic_relation_at(dep_rel.id, None).unwrap().unwrap().qualifier.as_deref(), Some("support"));

        // Generic inspect Exact(1) vs Head + RevisionConflict + rollback on blank replacement + fanout retract.
        let InspectedRecord::Claim(hist) = t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Exact(1)).unwrap().unwrap() else { panic!() };
        assert_eq!((hist.header.state, hist.proposition.as_deref()), (RecordState::Active, Some("note_marker exactly")));
        let InspectedRecord::Claim(head) = t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Head).unwrap().unwrap() else { panic!() };
        assert_eq!(head.header.state, RecordState::Superseded);
        assert!(t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Exact(99)).unwrap().is_none());
        assert!(matches!(
            t.correct_user_claim(OperationContext::new(Actor::User), CorrectUserClaim { target: rem.claim.id, expected_revision: 1, temporal: TemporalFacts::observed_at(201), evidence_text: "s".into(), replacement_proposition: "s".into() }),
            Err(MemoryError::RevisionConflict { expected: 1, actual: 2 })
        ));
        assert!(matches!(
            t.correct_user_claim(OperationContext::new(Actor::User), CorrectUserClaim { target: corr.replacement.id, expected_revision: 1, temporal: TemporalFacts::observed_at(202), evidence_text: "uncommitted".into(), replacement_proposition: " ".into() }),
            Err(MemoryError::InvalidInput(_))
        ));
        assert!(t.recall_personal("uncommitted").citations.is_empty());

        let r_src = t.imported("generic_retract_marker");
        let rc = t.claim(500, "generic_retract_marker derived", vec![r_src.id]);
        let rr = t.relation(RecordRef::Claim(rc.id), RecordRef::Evidence(r_src.id), RelationKind::DerivedFrom, vec![r_src.id], None);
        let ret = t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(r_src.id), 1).unwrap();
        assert_eq!((ret.target.revision, ret.invalidated.len()), (2, 6));
        assert_eq!(t.inspect_semantic_relation_at(rr.id, None).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert!(t.recall_personal("generic_retract_marker").citations.is_empty());
    }

    #[test]
    fn unicode_lexical_lifecycle_and_recall_feedback() {
        let t = TestDb::new();
        let earlier = t.user_ev(100, "我喜欢本地记忆系统");
        t.user_ev(150, "Résumé notes");
        let recalled = t.recall_personal("记忆系统");
        assert_eq!((recalled.citations.len(), recalled.citations[0].record), (1, RecordRef::Evidence(earlier.id)));
        assert!(t.recall_personal("我喜欢本地记忆系统").citations[0].exact_match);
        assert_eq!(t.recall_personal("RÉSUMÉ").citations[0].text, "Résumé notes");

        let case = t.inspect_recall_case(recalled.case_id).unwrap().unwrap();
        let case_json = serde_json::to_string(&case).unwrap();
        assert!(!case_json.contains("记忆系统") && !case_json.contains("text"));

        // Bounds on visible scopes & typed TerminalTurn digest hiding raw source_event_id.
        let scopes = (0..=MAX_RECALL_SCOPES).map(|_| Scope::Session(Ulid::new())).collect();
        assert!(matches!(t.recall(RecallQuery { text: "b".into(), scopes, valid_at_ms: None, limit: 10 }), Err(MemoryError::InvalidInput(_))));
        let sess = Scope::Session(Ulid::new());
        let raw_id = "run-018f-private-linkage";
        let out = t.ev(Actor::System, EvidenceClass::ActionOutcome, sess.clone(), 100, EvidenceLifecycle::TerminalTurn { source_event_id: raw_id.into(), status: TerminalTurnStatus::Failed }, "terminal_marker").unwrap();
        t.ev(Actor::Assistant, EvidenceClass::AssistantUtterance, sess.clone(), 101, EvidenceLifecycle::Direct, "terminal_marker spec").unwrap();
        let sess_rec = t.recall(RecallQuery { text: "terminal_marker".into(), scopes: vec![sess], valid_at_ms: None, limit: 10 }).unwrap();
        assert_eq!((sess_rec.citations.len(), sess_rec.citations[0].record), (1, RecordRef::Evidence(out.id)));
        let stored = t.inspect_evidence(out.id).unwrap().unwrap();
        assert!(!serde_json::to_string(&(stored, sess_rec)).unwrap().contains(raw_id));

        // Recall feedback is validated and non-mutating.
        let rem = t.remember(500, "feedback_marker fact");
        let fb_case = t.recall_case_for("feedback_marker fact");
        t.record_recall_feedback(OperationContext::new(Actor::Operator), NewRecallFeedback {
            recall_case_id: fb_case.id,
            recall_case_revision: fb_case.revision,
            candidate: Some(RecordRevisionPin { record: RecordRef::Claim(rem.claim.id), revision: 1 }),
            kind: RecallFeedbackKind::Irrelevant,
        }).unwrap();
        assert_eq!(t.inspect_claim_at(rem.claim.id, None).unwrap().unwrap().header.state, RecordState::Active);
        assert!(matches!(t.record_recall_feedback(OperationContext::new(Actor::Operator), NewRecallFeedback { recall_case_id: fb_case.id, recall_case_revision: fb_case.revision, candidate: None, kind: RecallFeedbackKind::Relevant }), Err(MemoryError::InvalidInput(_))));
    }

    #[test]
    fn proposal_lifecycle_budgets_findings_and_stale_purge_handling() {
        let mut t = TestDb::new();
        let src = t.imported("Ada wrote proposal_atomic_marker");
        let case = t.recall_case_for("proposal_atomic_marker");
        let (ed, cd, rd) = (ProposalDraftId::new(), ProposalDraftId::new(), ProposalDraftId::new());
        let job_id = ProposalSourceJobId::new();
        let sub_op = OperationContext::new(Actor::Assistant);
        let bundle = NewProposalBundle {
            source_job_id: job_id,
            scope: Scope::Personal,
            source_evidence: vec![EvidenceRevisionPin { id: src.id, revision: 1 }],
            changes: vec![
                ProposalChange::CreateEntity { draft_id: ed, kind: EntityKind::Person, temporal: TemporalFacts::observed_at(500), canonical_name: "Ada Lovelace proposal_atomic_marker".into(), aliases: vec!["Ada".into()], evidence_ids: vec![src.id] },
                ProposalChange::CreateClaim { draft_id: cd, domain: ClaimDomain::ExternalFact, temporal: TemporalFacts::observed_at(500), proposition: "Ada wrote proposal_atomic_marker".into(), evidence_ids: vec![src.id] },
                ProposalChange::CreateRelation { draft_id: rd, from: ProposalEndpoint::Draft(ed), to: ProposalEndpoint::Draft(cd), kind: RelationKind::About, evidence_ids: vec![src.id], qualifier: None },
            ],
        };
        let prop = t.submit_proposal(sub_op, bundle.clone()).unwrap();
        assert_eq!(t.submit_proposal(sub_op, bundle).unwrap(), prop);
        let pending_a = t.submit_entity_proposal(src.id, "pending A");
        let review = t.approve(&prop, &case);
        assert_eq!(t.list_pending_proposals(10).unwrap().into_iter().map(|h| h.id).collect::<Vec<_>>(), vec![pending_a.id]);
        assert_eq!(t.list_awaiting_adjudication(10).unwrap().into_iter().map(|h| h.id).collect::<Vec<_>>(), vec![prop.id]);
        assert_eq!(t.latest_proposal_review(prop.id).unwrap().unwrap().header.id, review.review_case_id);

        for actor in [Actor::Assistant, Actor::System] {
            assert!(matches!(t.accept_op(OperationContext::new(actor), prop.id, review.proposal.revision, &review, review.review_revision), Err(MemoryError::Unauthorized)));
        }
        let op = OperationContext::new(Actor::Operator);
        let applied = t.accept_op(op, prop.id, review.proposal.revision, &review, review.review_revision).unwrap();
        let AppliedRecord::Entity(eid) = applied.draft_mappings.iter().find(|m| m.draft_id == ed).unwrap().record else { panic!() };
        assert!(t.recall_personal("Ada Lovelace").citations.iter().any(|c| c.record == RecordRef::Entity(eid)));
        t.reopen();
        assert_eq!(t.proposal_by_source_job(job_id).unwrap().unwrap().header.id, prop.id);
        assert_eq!(t.accept_op(op, prop.id, review.proposal.revision, &review, review.review_revision).unwrap(), applied);

        // Endpoint shape, finding validation, and bundle budgets.
        let (cd2, ed2) = (ProposalDraftId::new(), ProposalDraftId::new());
        assert!(matches!(
            t.propose(Scope::Personal, vec![src.id], vec![
                ProposalChange::CreateClaim { draft_id: cd2, domain: ClaimDomain::ExternalFact, temporal: TemporalFacts::observed_at(500), proposition: "c".into(), evidence_ids: vec![src.id] },
                ProposalChange::CreateEntity { draft_id: ed2, kind: EntityKind::Concept, temporal: TemporalFacts::observed_at(500), canonical_name: "e".into(), aliases: vec![], evidence_ids: vec![src.id] },
                ProposalChange::CreateRelation { draft_id: ProposalDraftId::new(), from: ProposalEndpoint::Draft(cd2), to: ProposalEndpoint::Draft(ed2), kind: RelationKind::Supersedes, evidence_ids: vec![src.id], qualifier: None },
            ]),
            Err(MemoryError::InvalidInput(m)) if m.contains("same-kind")
        ));
        let unrelated = t.imported("unrelated");
        assert!(matches!(
            t.review_proposal(OperationContext::new(Actor::Assistant), NewProposalReview {
                proposal_id: pending_a.id,
                proposal_revision: 1,
                recall_case_id: case.id,
                recall_case_revision: case.revision,
                verdict: ProposalReviewVerdict::NeedsUser,
                findings: vec![ProposalReviewFinding { code: ReviewFindingCode::AmbiguousIdentity, change_index: Some(0), pins: vec![RecordRevisionPin { record: RecordRef::Evidence(unrelated.id), revision: 1 }] }],
            }),
            Err(MemoryError::InvalidInput(_))
        ));
        let byte_changes = (0..17).map(|i| ProposalChange::CreateClaim { draft_id: ProposalDraftId::new(), domain: ClaimDomain::ExternalFact, temporal: TemporalFacts::observed_at(500), proposition: format!("{i}{}", "x".repeat(MAX_TEXT_BYTES - 2)), evidence_ids: vec![src.id] }).collect();
        assert!(matches!(t.propose(Scope::Personal, vec![src.id], byte_changes), Err(MemoryError::InvalidInput(m)) if m.contains("encoded bytes")));

        // Stale candidate/source & purge during review block apply cleanly.
        let cand = t.imported("candidate_stale_marker");
        let cand_case = t.recall_case_for("candidate_stale_marker");
        let p1 = t.submit_entity_proposal(src.id, "candidate_stale_entity");
        let r1 = t.approve(&p1, &cand_case);
        t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(cand.id), 1).unwrap();
        let stale_cand = t.accept_op(OperationContext::new(Actor::Operator), p1.id, r1.proposal.revision, &r1, r1.review_revision + 1).unwrap();
        assert_eq!(stale_cand.proposal.status, ProposalStatus::Stale);
        assert!(stale_cand.changed_records.is_empty());

        let stale_src = t.imported("stale_src_marker");
        let stale_case = t.recall_case_for("stale_src_marker");
        let p2 = t.submit_entity_proposal(stale_src.id, "must_not_apply");
        let r2 = t.approve(&p2, &stale_case);
        t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(stale_src.id), 1).unwrap();
        let adj_op = OperationContext::new(Actor::Operator);
        let stale_res = t.accept_op(adj_op, p2.id, r2.proposal.revision + 1, &r2, r2.review_revision + 1).unwrap();
        assert_eq!(stale_res.proposal.status, ProposalStatus::Stale);
        assert!(stale_res.changed_records.is_empty());
        assert_eq!(t.audit_events(usize::MAX).unwrap().into_iter().find(|e| e.operation_id == adj_op.id).unwrap().adjudication, Some(AdjudicationAudit { decision: ProposalDecision::Accept, authority: AdjudicationAuthority::ExplicitOperator }));

        let purge_src = t.imported("purge_review_marker");
        let purge_case = t.recall_case_for("purge_review_marker");
        let p3 = t.submit_entity_proposal(purge_src.id, "purge_review_entity");
        let r3 = t.approve(&p3, &purge_case);
        let prev = t.preview_purge(Actor::Operator, RecordRef::Evidence(purge_src.id)).unwrap();
        t.commit_purge(OperationContext::new(Actor::Operator), prev).unwrap();
        assert!(t.inspect_proposal(p3.id).unwrap().unwrap().changes.is_none());
        assert!(matches!(t.accept_op(OperationContext::new(Actor::Operator), p3.id, r3.proposal.revision + 1, &r3, r3.review_revision + 1), Err(MemoryError::InvalidInput(_))));
    }

    #[test]
    fn purge_preview_expiry_closure_retraction_and_large_fanout() {
        let t = TestDb::new();
        let src = t.imported("secret preference source");
        let c = t.claim(500, "secret preference claim", vec![src.id]);
        let r = t.relation(RecordRef::Claim(c.id), RecordRef::Evidence(src.id), RelationKind::DerivedFrom, vec![src.id], None);

        assert!(matches!(t.preview_purge(Actor::Assistant, RecordRef::Evidence(src.id)), Err(MemoryError::Unauthorized)));
        let preview = t.preview_purge(Actor::Operator, RecordRef::Evidence(src.id)).unwrap();
        assert_eq!((preview.payloads_to_make_unavailable, preview.invalidations.len()), (7, 6));
        let mut expired = preview.clone();
        expired.issued_at_ms = 0;
        expired.expires_at_ms = 1;
        assert!(matches!(t.commit_purge(OperationContext::new(Actor::Operator), expired), Err(MemoryError::InvalidInput(m)) if m.contains("expired")));

        let op = OperationContext::new(Actor::Operator);
        let receipt = t.commit_purge(op, preview.clone()).unwrap();
        assert_eq!(t.commit_purge(op, preview).unwrap(), receipt);
        assert_eq!((receipt.target.state, receipt.invalidated.len(), receipt.payloads_made_unavailable), (RecordState::Purged, 6, 7));
        assert!(t.inspect_claim_at(c.id, None).unwrap().unwrap().proposition.is_none());
        assert!(!t.inspect_semantic_relation_at(r.id, None).unwrap().unwrap().payload_available);
        assert!(t.recall_personal("secret preference").citations.is_empty());

        // Retraction and purge past 4,096 reverse edges.
        let big_src = t.imported("large fanout");
        let big_case = t.recall_case_for("large fanout");
        let mut samples = Vec::new();
        for bundle in 0..33 {
            let changes = (0..MAX_PROPOSAL_CHANGES).map(|i| ProposalChange::CreateClaim { draft_id: ProposalDraftId::new(), domain: ClaimDomain::ExternalFact, temporal: TemporalFacts::observed_at(500), proposition: format!("fanout {bundle} {i}"), evidence_ids: vec![big_src.id] }).collect();
            let p = t.propose(Scope::Personal, vec![big_src.id], changes).unwrap();
            let rev = t.approve(&p, &big_case);
            let app = t.accept_op(OperationContext::new(Actor::Operator), p.id, rev.proposal.revision, &rev, rev.review_revision).unwrap();
            samples.push(app.draft_mappings[0].record);
        }
        assert!(t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(big_src.id), 1).unwrap().invalidated.len() > 4_096);
        let big_prev = t.preview_purge(Actor::Operator, RecordRef::Evidence(big_src.id)).unwrap();
        assert!(big_prev.invalidations.len() > 4_096 && t.commit_purge(OperationContext::new(Actor::Operator), big_prev).unwrap().invalidated.is_empty());
        let AppliedRecord::Claim(sample_id) = samples[0] else { panic!() };
        assert!(t.inspect_claim_at(sample_id, None).unwrap().unwrap().proposition.is_none());
    }

    #[test]
    fn artifact_snapshots_passages_purge_closures_and_blob_linearization() {
        let mut t = TestDb::new();
        let (col, snap) = t.artifact_fixture(vec![0, 255, 7, 42, 1, 2, 3, 4]);
        assert_eq!(t.materialize_artifact_snapshot(snap.id).unwrap().unwrap().bytes, vec![0, 255, 7, 42, 1, 2, 3, 4]);
        let batch = t.pass(snap.id, 0, "  exact passage artifact_recall_marker ");
        let p0 = &batch.passages[0];
        let recalled = t.recall(RecallQuery { text: "artifact_recall_marker".into(), scopes: vec![Scope::Artifact(col.id.0)], valid_at_ms: None, limit: 10 }).unwrap();
        assert!(matches!(recalled.citations[0].evidence[0].artifact, Some(ArtifactEvidenceProvenance::Passage { passage_id, .. }) if passage_id == p0.id));

        // Ordinal uniqueness + reopen + metadata ops never read blob.
        t.reopen();
        assert!(matches!(t.create_artifact_passages(OperationContext::new(Actor::System), NewArtifactPassageBatch {
            snapshot_id: snap.id,
            expected_snapshot_revision: 1,
            passages: vec![NewArtifactPassage { locator: loc(0), text: "dup".into() }],
        }), Err(MemoryError::InvalidInput(m)) if m.contains("ordinal 0")));

        let (_mc, max_snap) = t.artifact_fixture(vec![0xa5; MAX_ARTIFACT_SNAPSHOT_BYTES]);
        t.artifact_snapshot_blobs.remove(id_key(max_snap.id.0)).unwrap();
        t.inspect(RecordRef::ArtifactSnapshot(max_snap.id), RevisionSelector::Head).unwrap().unwrap();
        let mp = t.preview_purge(Actor::Operator, RecordRef::ArtifactSnapshot(max_snap.id)).unwrap();
        t.commit_purge(OperationContext::new(Actor::Operator), mp).unwrap();

        // Collection purge closes passages & claims; concurrent materialize vs purge linearizes at write_lock.
        let t_arc = TestDb::new();
        let (c4, s4) = t_arc.artifact_fixture(vec![7; 128]);
        let p4 = t_arc.pass(s4.id, 0, "derived").passages.pop().unwrap();
        let d4 = ProposalDraftId::new();
        let app = t_arc.propose_and_accept(Scope::Artifact(c4.id.0), vec![p4.evidence.id], vec![ProposalChange::CreateClaim {
            draft_id: d4,
            domain: ClaimDomain::ArtifactContent,
            temporal: TemporalFacts::observed_at(42),
            proposition: "claim from collection".into(),
            evidence_ids: vec![p4.evidence.id],
        }]);
        let AppliedRecord::Claim(cl_id) = app.draft_mappings[0].record else { panic!() };
        let (_parent, db) = t_arc.into_arc();
        let prev4 = db.preview_purge(Actor::Operator, RecordRef::ArtifactCollection(c4.id)).unwrap();
        assert!(prev4.invalidations.iter().any(|d| d.record == RecordRef::Claim(cl_id)));
        let (observed, cont, purge_started) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        let mat = {
            let (db, o, c) = (Arc::clone(&db), Arc::clone(&observed), Arc::clone(&cont));
            thread::spawn(move || db.materialize_artifact_snapshot_with_observer(s4.id, || { o.wait(); c.wait(); }))
        };
        observed.wait();
        let purger = {
            let (db, ps) = (Arc::clone(&db), Arc::clone(&purge_started));
            thread::spawn(move || { ps.wait(); db.commit_purge(OperationContext::new(Actor::Operator), prev4) })
        };
        purge_started.wait();
        cont.wait();
        assert_eq!(mat.join().unwrap().unwrap().unwrap().bytes, vec![7; 128]);
        purger.join().unwrap().unwrap();
        assert!(db.materialize_artifact_snapshot(s4.id).unwrap().is_none());
        assert!(db.inspect_claim_at(cl_id, None).unwrap().unwrap().proposition.is_none());
    }
}
