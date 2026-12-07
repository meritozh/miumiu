//! Clean-slate, evidence-first memory storage.
//!
//! This module deliberately does not share records or persisted formats with the
//! legacy `MemoryNode` database.  The manifest is checked before fjall is opened,
//! so an old or otherwise unrecognised root is never adopted accidentally.

use crate::store_format::{
    require_managed_store, StoreEraId, StoreFormatError, StoreLease,
    StoreManifest as OuterStoreManifest,
};
use fjall::{Config, Keyspace, PartitionCreateOptions, PartitionHandle, PersistMode};
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use ulid::Ulid;

#[path = "context/mod.rs"]
pub mod context;

/// Exact outer format recognized by both native opening and reset planning.
pub const MEMORY_STORE_FORMAT_ID: &str = "mmdb-native-memory-v1";

const PART_NATIVE_METADATA: &str = "native_internal_metadata_v1";
const NATIVE_METADATA_KEY: &[u8] = b"native-memory-metadata";
const PART_REVISIONS: &str = "native_revisions_v2";
const PART_AVAILABILITY: &str = "native_availability_v2";
const PART_HEADS: &str = "native_heads_v2";
const PART_INDEXES: &str = "native_indexes_v2";
const PART_ARTIFACT_SNAPSHOT_BLOBS: &str = "native_artifact_snapshot_blobs_v1";
const PART_PAYLOADS: &str = "native_erasable_payloads_v1";
const PART_LEXICAL_DOCS: &str = "native_lexical_documents_v1";
const PART_LEXICAL_POSTINGS: &str = "native_lexical_postings_v1";
const PART_TIME_INDEX: &str = "native_observed_time_v1";
const PART_DEPENDENCIES: &str = "native_dependencies_v1";
const PART_AUDIT: &str = "native_audit_events_v1";
const PART_OPERATIONS: &str = "native_operations_v1";

const IDX_PROPOSAL_SOURCES: u8 = 0x01;
const IDX_PENDING_PROPOSALS: u8 = 0x02;
const IDX_AWAITING_ADJUDICATION: u8 = 0x03;
const IDX_LATEST_PROPOSAL_REVIEW: u8 = 0x04;
const IDX_ARTIFACT_PASSAGE_ORDINALS: u8 = 0x05;
const IDX_ARTIFACT_BY_EVIDENCE: u8 = 0x06;
const IDX_RECALL_FEEDBACK: u8 = 0x07;
const IDX_RECALL_CASES: u8 = 0x08;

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
    Io(#[from] std::io::Error),
    #[error("{0}")]
    StoreFormat(#[from] StoreFormatError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("codec error: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("corrupt native memory store: {0}")]
    Corrupt(String),
    #[error("refusing to initialize an existing store root: {}", .0.display())]
    StoreAlreadyExists(PathBuf),
    #[error("native metadata era {internal} does not match outer store era {outer}")]
    StoreEraMismatch { outer: String, internal: String },
    #[error("record not found: {0:?}")]
    NotFound(RecordRef),
    #[error("operation {0} was already used for a different mutation")]
    OperationConflict(OperationId),
    #[error("revision conflict: expected {expected}, current revision is {actual}")]
    RevisionConflict { expected: u64, actual: u64 },
    #[error("evidence {evidence_id} of class {class:?} is inadmissible for {domain:?}")]
    InadmissibleSource {
        evidence_id: EvidenceId,
        class: EvidenceClass,
        domain: ClaimDomain,
    },
    #[error("evidence {0} is unavailable")]
    SourceUnavailable(EvidenceId),
    #[error("record scopes do not match")]
    ScopeMismatch,
    #[error("actor is not authorized for this operation")]
    Unauthorized,
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("purge preview no longer matches current state")]
    StalePurgePreview,
    #[error("purge preview is not valid before {issued_at_ms}ms (now {now_ms}ms)")]
    PurgePreviewNotYetValid { issued_at_ms: i64, now_ms: i64 },
    #[error("purge preview expired at {expires_at_ms}ms (now {now_ms}ms)")]
    PurgePreviewExpired { expires_at_ms: i64, now_ms: i64 },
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
    Workspace(Ulid),
    Session(Ulid),
    Artifact(Ulid),
    System,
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
        /// Opaque caller-owned event or run identifier. It is intentionally
        /// not parsed as a storage-native ID.
        source_event_id: String,
        status: TerminalTurnStatus,
    },
}

/// Content-free lifecycle truth persisted in evidence headers and citations.
/// Caller-owned terminal identifiers are replaced by a store-keyed digest at
/// the ingestion boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EvidenceLifecycleTruth {
    Direct,
    TerminalTurn {
        source_event_digest: [u8; 32],
        status: TerminalTurnStatus,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct EvidenceAvailabilityRevision {
    pub evidence_id: EvidenceId,
    pub revision: u64,
    pub state: RecordState,
    pub recorded_at_ms: i64,
    pub operation_id: OperationId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    pub header: EvidenceHeader,
    pub availability: EvidenceAvailabilityRevision,
    /// `None` means that the separately stored erasable payload is unavailable.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceReceipt {
    pub id: EvidenceId,
    pub availability_revision: u64,
}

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
pub struct ArtifactAvailabilityRevision<I> {
    pub id: I,
    pub revision: u64,
    pub state: RecordState,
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
pub struct ArtifactCollectionReceipt {
    pub id: ArtifactCollectionId,
    pub availability_revision: u64,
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
pub struct ArtifactRange {
    pub start: u64,
    pub end_exclusive: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLocator {
    pub ordinal: u32,
    pub byte_range: Option<ArtifactRange>,
    pub page_range: Option<ArtifactRange>,
    pub time_range_ms: Option<ArtifactRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct NewClaim {
    pub domain: ClaimDomain,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    pub proposition: String,
    pub evidence_ids: Vec<EvidenceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RememberUserClaim {
    pub domain: ClaimDomain,
    pub scope: Scope,
    pub temporal: TemporalFacts,
    /// The user's original assertion, retained as immutable evidence.
    pub evidence_text: String,
    /// The durable proposition derived from that assertion.
    pub proposition: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectUserClaim {
    pub target: ClaimId,
    pub expected_revision: u64,
    pub temporal: TemporalFacts,
    /// The user's original correction, retained as immutable evidence.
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
pub struct ClaimReceipt {
    pub id: ClaimId,
    pub revision: u64,
    pub state: RecordState,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityReceipt {
    pub id: EntityId,
    pub revision: u64,
    pub state: RecordState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
pub struct NewSemanticRelation {
    pub from: RecordRef,
    pub to: RecordRef,
    pub kind: RelationKind,
    pub scope: Scope,
    pub evidence_ids: Vec<EvidenceId>,
    pub qualifier: Option<String>,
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
pub struct RelationReceipt {
    pub id: RelationId,
    pub revision: u64,
    pub state: RecordState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallQuery {
    pub text: String,
    pub scopes: Vec<Scope>,
    pub observed_from_ms: Option<i64>,
    /// Exclusive upper bound.
    pub observed_to_ms: Option<i64>,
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
    ExplicitUser,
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
    ClaimCreated,
    RelationCreated,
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
pub enum AuditOutcome {
    Committed,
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
    pub outcome: AuditOutcome,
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
struct StoredOperation {
    digest: [u8; 32],
    receipt: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LexicalDocument {
    record: RecordRef,
    revision: u64,
    scope: Scope,
    temporal: TemporalFacts,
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
    context: Option<context::ContextPartitions>,
    era_id: EraId,
    digest_key: [u8; 32],
    revisions: PartitionHandle,
    availability: PartitionHandle,
    heads: PartitionHandle,
    indexes: PartitionHandle,
    artifact_snapshot_blobs: PartitionHandle,
    payloads: PartitionHandle,
    lexical_docs: PartitionHandle,
    lexical_postings: PartitionHandle,
    time_index: PartitionHandle,
    dependencies: PartitionHandle,
    audit: PartitionHandle,
    operations: PartitionHandle,
    write_lock: Mutex<()>,
    _lease: StoreLease,
}

impl MemoryDatabase {
    /// Explicitly initialize a new store at an absent path, write the sole
    /// outer marker, and then open it through the same validation path as every
    /// later process.
    pub fn create(root: impl AsRef<Path>) -> MemoryResult<Self> {
        Self::create_format(root.as_ref(), MEMORY_STORE_FORMAT_ID)
    }

    /// Create a fresh context store. Existing roots are never adopted or reset.
    pub fn create_context(root: impl AsRef<Path>) -> MemoryResult<Self> {
        Self::create_format(root.as_ref(), context::CONTEXT_STORE_FORMAT_ID)
    }

    fn create_format(root: &Path, format_id: &str) -> MemoryResult<Self> {
        let lease = StoreLease::acquire(root)?;
        match fs::symlink_metadata(root) {
            Ok(_) => return Err(MemoryError::StoreAlreadyExists(root.to_path_buf())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(MemoryError::Io(error)),
        }
        fs::create_dir(root)?;
        let store_era_id = StoreEraId::new();
        OuterStoreManifest::new(format_id, store_era_id)?.write_new(root)?;
        Self::open_with_lease(root, lease, true, format_id)
    }

    /// Open only an existing root with the exact clean-store marker and format.
    /// The outer check happens before fjall sees the path.
    pub fn open(root: impl AsRef<Path>) -> MemoryResult<Self> {
        Self::open_format(root.as_ref(), MEMORY_STORE_FORMAT_ID)
    }

    /// Open the context format without converting or modifying an older format.
    pub fn open_context(root: impl AsRef<Path>) -> MemoryResult<Self> {
        Self::open_format(root.as_ref(), context::CONTEXT_STORE_FORMAT_ID)
    }

    fn open_format(root: &Path, format_id: &str) -> MemoryResult<Self> {
        let lease = StoreLease::acquire(root)?;
        let allow_metadata_initialization = root_contains_only_outer_manifest(root)?;
        Self::open_with_lease(root, lease, allow_metadata_initialization, format_id)
    }

    fn open_with_lease(
        root: &Path,
        lease: StoreLease,
        allow_metadata_initialization: bool,
        format_id: &str,
    ) -> MemoryResult<Self> {
        let managed = require_managed_store(root, format_id)?;
        let outer_store_era_id = managed.manifest().store_era_id().as_str().to_owned();
        let era_ulid = outer_store_era_id.parse::<Ulid>().map_err(|error| {
            MemoryError::Corrupt(format!("outer store era is not a ULID: {error}"))
        })?;
        let keyspace = Config::new(managed.canonical_root())
            .open()
            .map_err(|error| MemoryError::Storage(error.to_string()))?;
        let metadata_partition = open_partition(&keyspace, PART_NATIVE_METADATA)?;
        let metadata = load_or_create_native_metadata(
            &keyspace,
            &metadata_partition,
            &outer_store_era_id,
            allow_metadata_initialization,
        )?;
        if metadata.store_era_id != outer_store_era_id {
            return Err(MemoryError::StoreEraMismatch {
                outer: outer_store_era_id,
                internal: metadata.store_era_id,
            });
        }
        Ok(Self {
            context: (format_id == context::CONTEXT_STORE_FORMAT_ID)
                .then(|| context::ContextPartitions::open(&keyspace))
                .transpose()?,
            revisions: open_partition(&keyspace, PART_REVISIONS)?,
            availability: open_partition(&keyspace, PART_AVAILABILITY)?,
            heads: open_partition(&keyspace, PART_HEADS)?,
            indexes: open_partition(&keyspace, PART_INDEXES)?,
            artifact_snapshot_blobs: open_partition(&keyspace, PART_ARTIFACT_SNAPSHOT_BLOBS)?,
            payloads: open_partition(&keyspace, PART_PAYLOADS)?,
            lexical_docs: open_partition(&keyspace, PART_LEXICAL_DOCS)?,
            lexical_postings: open_partition(&keyspace, PART_LEXICAL_POSTINGS)?,
            time_index: open_partition(&keyspace, PART_TIME_INDEX)?,
            dependencies: open_partition(&keyspace, PART_DEPENDENCIES)?,
            audit: open_partition(&keyspace, PART_AUDIT)?,
            operations: open_partition(&keyspace, PART_OPERATIONS)?,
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
        let mut separated = Vec::with_capacity(domain.len() + input.len() + 9);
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
        input.text = validate_exact_evidence_text(input.text, "evidence text")?;
        validate_evidence_capture(operation.actor, input.class, &input.lifecycle)?;
        let digest = self.mutation_digest("capture_evidence", operation.actor, &input)?;
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let recorded_at_ms = now_ms();
        let id = EvidenceId::new();
        let lifecycle = self.evidence_lifecycle_truth(&input.lifecycle);
        let header = EvidenceHeader {
            id,
            class: input.class,
            captured_by: operation.actor,
            scope: input.scope.clone(),
            temporal: input.temporal,
            lifecycle,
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
        let record = RecordRef::Evidence(id);
        let Some(header): Option<EvidenceHeader> = self.get_rev(record, 0)? else {
            return Ok(None);
        };
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => match self.get_head_rev(record)? {
                Some(r) => (r, true),
                None => return Err(MemoryError::Corrupt(format!("evidence {id} has no head"))),
            },
        };
        let Some(availability): Option<EvidenceAvailabilityRevision> = self.get_avail(record, rev)?
        else {
            return if strict {
                Err(MemoryError::Corrupt(format!(
                    "evidence {id} is missing availability revision {rev}"
                )))
            } else {
                Ok(None)
            };
        };
        let text = if availability.state == RecordState::Purged {
            None
        } else {
            get_payload(&self.payloads, record)?
        };
        Ok(Some(EvidenceRecord {
            header,
            availability,
            text,
        }))
    }

    pub fn inspect_artifact_collection(
        &self,
        id: ArtifactCollectionId,
    ) -> MemoryResult<Option<ArtifactCollectionRecord>> {
        self.inspect_artifact_collection_at(id, None)
    }

    fn inspect_artifact_collection_at(
        &self,
        id: ArtifactCollectionId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactCollectionRecord>> {
        let record = RecordRef::ArtifactCollection(id);
        let Some(header): Option<ArtifactCollectionHeader> = self.get_rev(record, 0)? else {
            return Ok(None);
        };
        let rev = match revision {
            Some(r) => r,
            None => self.get_head_rev(record)?.ok_or_else(|| {
                MemoryError::Corrupt(format!("artifact collection {id} has no head"))
            })?,
        };
        let Some(availability): Option<ArtifactAvailabilityRevision<ArtifactCollectionId>> =
            self.get_avail(record, rev)?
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

    pub fn inspect_artifact_snapshot(
        &self,
        id: ArtifactSnapshotId,
    ) -> MemoryResult<Option<ArtifactSnapshotRecord>> {
        self.inspect_artifact_snapshot_at(id, None)
    }

    fn inspect_artifact_snapshot_at(
        &self,
        id: ArtifactSnapshotId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactSnapshotRecord>> {
        let record = RecordRef::ArtifactSnapshot(id);
        let Some(header): Option<ArtifactSnapshotHeader> = self.get_rev(record, 0)? else {
            return Ok(None);
        };
        let rev = match revision {
            Some(r) => r,
            None => self.get_head_rev(record)?.ok_or_else(|| {
                MemoryError::Corrupt(format!("artifact snapshot {id} has no head"))
            })?,
        };
        let Some(availability): Option<ArtifactAvailabilityRevision<ArtifactSnapshotId>> =
            self.get_avail(record, rev)?
        else {
            return Ok(None);
        };
        let payload: Option<ArtifactSnapshotPayload> = if availability.state == RecordState::Purged
        {
            None
        } else {
            get_decoded(&self.payloads, payload_key(record))?
        };
        Ok(Some(ArtifactSnapshotRecord {
            header,
            availability,
            media_type: payload.as_ref().map(|payload| payload.media_type.clone()),
            content_digest: payload.as_ref().map(|payload| payload.content_digest),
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
        // Keep metadata, erasable payload, and blob observation on the same
        // side of any concurrent retract/purge commit. Without this gate a
        // purge between the metadata and blob reads could either surface a
        // false corruption error or return bytes after the purge linearized.
        let _guard = self.write_lock.lock();
        let Some(record) = self.inspect_artifact_snapshot(id)? else {
            return Ok(None);
        };
        if !record.payload_available {
            return Ok(None);
        }
        let media_type = record.media_type.ok_or_else(|| {
            MemoryError::Corrupt(format!("artifact snapshot {id} has incomplete metadata"))
        })?;
        let content_digest = record.content_digest.ok_or_else(|| {
            MemoryError::Corrupt(format!("artifact snapshot {id} has incomplete metadata"))
        })?;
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

    pub fn inspect_artifact_passage(
        &self,
        id: ArtifactPassageId,
    ) -> MemoryResult<Option<ArtifactPassageRecord>> {
        self.inspect_artifact_passage_at(id, None)
    }

    fn inspect_artifact_passage_at(
        &self,
        id: ArtifactPassageId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ArtifactPassageRecord>> {
        let record = RecordRef::ArtifactPassage(id);
        let Some(header): Option<ArtifactPassageHeader> = self.get_rev(record, 0)? else {
            return Ok(None);
        };
        let rev = match revision {
            Some(r) => r,
            None => self.get_head_rev(record)?.ok_or_else(|| {
                MemoryError::Corrupt(format!("artifact passage {id} has no head"))
            })?,
        };
        let Some(availability): Option<ArtifactAvailabilityRevision<ArtifactPassageId>> =
            self.get_avail(record, rev)?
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
        input.label =
            validate_exact_bounded_text(input.label, "artifact label", MAX_ARTIFACT_LABEL_BYTES)?;
        let digest = self.mutation_digest("create_artifact_collection", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let id = ArtifactCollectionId::new();
        let recorded_at_ms = now_ms();
        let header = ArtifactCollectionHeader {
            id,
            scope: Scope::Artifact(id.0),
            created_by: operation.actor,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let availability = ArtifactAvailabilityRevision {
            id,
            revision: 1,
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ArtifactCollectionReceipt {
            id,
            availability_revision: 1,
        };
        let record = RecordRef::ArtifactCollection(id);
        let mut batch = self.durable_batch();
        self.put_rev(&mut batch, record, 0, &header)?;
        self.put_avail(&mut batch, record, 1, &availability)?;
        batch.insert(&self.payloads, payload_key(record), input.label.as_bytes());
        let audit = self.new_audit_event(
            operation,
            AuditAction::ArtifactCollectionCreated,
            vec![record],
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
        input.media_type = validate_exact_bounded_text(
            input.media_type,
            "artifact media type",
            MAX_ARTIFACT_MEDIA_TYPE_BYTES,
        )?;
        if input.bytes.is_empty() || input.bytes.len() > MAX_ARTIFACT_SNAPSHOT_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "artifact snapshot bytes must contain 1..={MAX_ARTIFACT_SNAPSHOT_BYTES} bytes"
            )));
        }
        let digest = self.artifact_snapshot_mutation_digest(operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }
        let collection = self
            .inspect_artifact_collection(input.collection_id)?
            .ok_or(MemoryError::NotFound(RecordRef::ArtifactCollection(
                input.collection_id,
            )))?;
        require_active_revision(
            collection.availability.state,
            collection.availability.revision,
            input.expected_collection_revision,
        )?;
        let id = ArtifactSnapshotId::new();
        let evidence_id = EvidenceId::new();
        let content_digest = *blake3::hash(&input.bytes).as_bytes();
        let recorded_at_ms = now_ms();
        let scope = collection.header.scope;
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
        let availability = ArtifactAvailabilityRevision {
            id,
            revision: 1,
            state: RecordState::Active,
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
        self.put_rev(&mut batch, snapshot_ref, 0, &header)?;
        self.put_avail(&mut batch, snapshot_ref, 1, &availability)?;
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
        insert_bidirectional_dependency(
            &mut batch,
            &self.dependencies,
            snapshot_ref,
            RecordRef::Evidence(evidence_id),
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
        batch.insert(
            &self.dependencies,
            dependency_key(RecordRef::ArtifactCollection(input.collection_id), snapshot_ref),
            [],
        );
        let audit = self.new_audit_event(
            operation,
            AuditAction::ArtifactSnapshotImported,
            vec![snapshot_ref, RecordRef::Evidence(evidence_id)],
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
        let snapshot =
            self.inspect_artifact_snapshot(input.snapshot_id)?
                .ok_or(MemoryError::NotFound(RecordRef::ArtifactSnapshot(
                    input.snapshot_id,
                )))?;
        require_active_revision(
            snapshot.availability.state,
            snapshot.availability.revision,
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
        let recorded_at_ms = now_ms();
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
            let availability = ArtifactAvailabilityRevision {
                id,
                revision: 1,
                state: RecordState::Active,
                recorded_at_ms,
                operation_id: operation.id,
            };
            let passage_ref = RecordRef::ArtifactPassage(id);
            self.put_rev(&mut batch, passage_ref, 0, &header)?;
            self.put_avail(&mut batch, passage_ref, 1, &availability)?;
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
            insert_bidirectional_dependency(
                &mut batch,
                &self.dependencies,
                passage_ref,
                RecordRef::Evidence(evidence_id),
            );
            batch.insert(
                &self.dependencies,
                dependency_key(RecordRef::ArtifactSnapshot(input.snapshot_id), passage_ref),
                [],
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
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    /// Retract any active native record with revision CAS. Claims and semantic
    /// relations that depend on the target are invalidated in the same durable
    /// batch, so no recall can observe a live projection backed by a retracted
    /// source.
    pub fn retract(
        &self,
        operation: OperationContext,
        record: RecordRef,
        expected_revision: u64,
    ) -> MemoryResult<RetractionReceipt> {
        if operation.actor == Actor::Assistant {
            return Err(MemoryError::Unauthorized);
        }
        let mutation = RetractMutation {
            record,
            expected_revision,
        };
        let digest = self.mutation_digest("retract", operation.actor, &mutation)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let (_, state, actual_revision) = self.record_scope_state_revision(record)?;
        if actual_revision != expected_revision {
            return Err(MemoryError::RevisionConflict {
                expected: expected_revision,
                actual: actual_revision,
            });
        }
        if state != RecordState::Active {
            return Err(MemoryError::InvalidInput(
                "only an active record can be retracted".into(),
            ));
        }
        let dependencies = self.active_dependency_closure(record)?;
        let recorded_at_ms = now_ms();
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

        let mut invalidated = Vec::with_capacity(dependencies.len());
        for dependency in dependencies {
            let revision = self.append_state_revision(
                &mut batch,
                dependency.record,
                dependency.expected_revision,
                RecordState::Unsupported,
                operation.id,
                recorded_at_ms,
            )?;
            self.remove_lexical_document(&mut batch, dependency.record)?;
            invalidated.push(revision);
        }
        let receipt = RetractionReceipt {
            target,
            invalidated,
        };
        let mut subjects = vec![record];
        subjects.extend(receipt.invalidated.iter().map(|entry| entry.record));
        let audit = self.new_audit_event(
            operation,
            AuditAction::RecordRetracted,
            subjects,
            recorded_at_ms,
        );
        self.insert_audit(&mut batch, &audit)?;
        self.insert_operation(&mut batch, operation.id, digest, &receipt)?;
        commit(batch)?;
        Ok(receipt)
    }

    /// Atomically retain the user's assertion and activate the evidence-backed
    /// claim. A retry with the same operation ID returns the same two IDs.
    pub fn remember_user_claim(
        &self,
        operation: OperationContext,
        mut input: RememberUserClaim,
    ) -> MemoryResult<RememberReceipt> {
        if operation.actor != Actor::User {
            return Err(MemoryError::Unauthorized);
        }
        input.temporal.validate()?;
        input.evidence_text = validate_text(input.evidence_text, "evidence text")?;
        input.proposition = validate_text(input.proposition, "claim proposition")?;
        if !source_is_admissible(EvidenceClass::UserAssertion, input.domain) {
            return Err(MemoryError::InvalidInput(
                "a user assertion cannot support the requested claim domain".into(),
            ));
        }
        validate_claim_activation(
            operation.actor,
            input.domain,
            &[EvidenceClass::UserAssertion],
        )?;
        let digest = self.mutation_digest("remember_user_claim", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let recorded_at_ms = now_ms();
        let evidence_id = EvidenceId::new();
        let claim_id = ClaimId::new();
        let evidence_header = EvidenceHeader {
            id: evidence_id,
            class: EvidenceClass::UserAssertion,
            captured_by: Actor::User,
            scope: input.scope.clone(),
            temporal: input.temporal,
            lifecycle: EvidenceLifecycleTruth::Direct,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let claim_header = ClaimRevisionHeader {
            id: claim_id,
            revision: 1,
            previous_revision: None,
            domain: input.domain,
            scope: input.scope.clone(),
            temporal: input.temporal,
            evidence_ids: vec![evidence_id],
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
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
        let audit = self.new_audit_event(
            operation,
            AuditAction::UserClaimRemembered,
            vec![RecordRef::Evidence(evidence_id), RecordRef::Claim(claim_id)],
            recorded_at_ms,
        );

        let mut batch = self.durable_batch();
        self.stage_evidence(&mut batch, &evidence_header, &input.evidence_text)?;
        self.stage_claim(&mut batch, &claim_header, &input.proposition)?;
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    /// Atomically capture a user's correction, supersede the old claim, create
    /// its replacement and the explicit `Supersedes` relation, and invalidate
    /// relations that still project the old claim as active.
    pub fn correct_user_claim(
        &self,
        operation: OperationContext,
        mut input: CorrectUserClaim,
    ) -> MemoryResult<CorrectionReceipt> {
        if operation.actor != Actor::User {
            return Err(MemoryError::Unauthorized);
        }
        input.temporal.validate()?;
        input.evidence_text = validate_text(input.evidence_text, "evidence text")?;
        input.replacement_proposition =
            validate_text(input.replacement_proposition, "replacement proposition")?;
        let digest = self.mutation_digest("correct_user_claim", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let current = self
            .inspect_claim(input.target)?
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
        if !source_is_admissible(EvidenceClass::UserCorrection, current.header.domain) {
            return Err(MemoryError::InvalidInput(
                "a user correction cannot support the target claim domain".into(),
            ));
        }
        validate_claim_activation(
            operation.actor,
            current.header.domain,
            &[EvidenceClass::UserCorrection],
        )?;
        let dependencies = self.active_dependency_closure(RecordRef::Claim(input.target))?;

        let recorded_at_ms = now_ms();
        let evidence_id = EvidenceId::new();
        let replacement_id = ClaimId::new();
        let relation_id = RelationId::new();
        let evidence_header = EvidenceHeader {
            id: evidence_id,
            class: EvidenceClass::UserCorrection,
            captured_by: Actor::User,
            scope: current.header.scope.clone(),
            temporal: input.temporal,
            lifecycle: EvidenceLifecycleTruth::Direct,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let replacement_header = ClaimRevisionHeader {
            id: replacement_id,
            revision: 1,
            previous_revision: None,
            domain: current.header.domain,
            scope: current.header.scope.clone(),
            temporal: input.temporal,
            evidence_ids: vec![evidence_id],
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let supersedes_header = SemanticRelationRevisionHeader {
            id: relation_id,
            revision: 1,
            previous_revision: None,
            from: RecordRef::Claim(replacement_id),
            to: RecordRef::Claim(input.target),
            kind: RelationKind::Supersedes,
            scope: current.header.scope.clone(),
            evidence_ids: vec![evidence_id],
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };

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
        let mut invalidated = Vec::with_capacity(dependencies.len());
        for dependency in dependencies {
            let revision = self.append_state_revision(
                &mut batch,
                dependency.record,
                dependency.expected_revision,
                RecordState::Unsupported,
                operation.id,
                recorded_at_ms,
            )?;
            self.remove_lexical_document(&mut batch, dependency.record)?;
            invalidated.push(revision);
        }

        self.stage_evidence(&mut batch, &evidence_header, &input.evidence_text)?;
        self.stage_claim(&mut batch, &replacement_header, &input.replacement_proposition)?;
        self.stage_relation(&mut batch, &supersedes_header, None)?;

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
            recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn create_claim(
        &self,
        operation: OperationContext,
        mut input: NewClaim,
    ) -> MemoryResult<ClaimReceipt> {
        if operation.actor == Actor::Assistant {
            return Err(MemoryError::Unauthorized);
        }
        input.temporal.validate()?;
        input.proposition = validate_text(input.proposition, "claim proposition")?;
        input.evidence_ids.sort();
        input.evidence_ids.dedup();
        if input.evidence_ids.is_empty() {
            return Err(MemoryError::InvalidInput(
                "a claim requires at least one evidence source".into(),
            ));
        }
        if input.evidence_ids.len() > MAX_EVIDENCE_SOURCES {
            return Err(MemoryError::InvalidInput(format!(
                "a claim cannot cite more than {MAX_EVIDENCE_SOURCES} evidence sources"
            )));
        }
        let digest = self.mutation_digest("create_claim", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let mut source_classes = Vec::with_capacity(input.evidence_ids.len());
        for evidence_id in &input.evidence_ids {
            let evidence = self
                .inspect_evidence(*evidence_id)?
                .ok_or(MemoryError::SourceUnavailable(*evidence_id))?;
            if evidence.availability.state != RecordState::Active {
                return Err(MemoryError::SourceUnavailable(*evidence_id));
            }
            if evidence.header.scope != input.scope {
                return Err(MemoryError::ScopeMismatch);
            }
            if !source_is_admissible(evidence.header.class, input.domain) {
                return Err(MemoryError::InadmissibleSource {
                    evidence_id: *evidence_id,
                    class: evidence.header.class,
                    domain: input.domain,
                });
            }
            source_classes.push(evidence.header.class);
        }
        validate_claim_activation(operation.actor, input.domain, &source_classes)?;

        let recorded_at_ms = now_ms();
        let id = ClaimId::new();
        let header = ClaimRevisionHeader {
            id,
            revision: 1,
            previous_revision: None,
            domain: input.domain,
            scope: input.scope.clone(),
            temporal: input.temporal,
            evidence_ids: input.evidence_ids.clone(),
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ClaimReceipt {
            id,
            revision: 1,
            state: RecordState::Active,
        };
        let audit = self.new_audit_event(
            operation,
            AuditAction::ClaimCreated,
            vec![RecordRef::Claim(id)],
            recorded_at_ms,
        );

        let mut batch = self.durable_batch();
        self.stage_claim(&mut batch, &header, &input.proposition)?;
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn inspect_claim(&self, id: ClaimId) -> MemoryResult<Option<ClaimRecord>> {
        self.inspect_claim_at(id, None)
    }

    fn inspect_claim_at(
        &self,
        id: ClaimId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<ClaimRecord>> {
        let record = RecordRef::Claim(id);
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => match self.get_head_rev(record)? {
                Some(r) => (r, true),
                None => return Ok(None),
            },
        };
        let Some(header): Option<ClaimRevisionHeader> = self.get_rev(record, rev)? else {
            return if strict {
                Err(MemoryError::Corrupt(format!(
                    "claim {id} is missing revision {rev}"
                )))
            } else {
                Ok(None)
            };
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

    pub fn create_semantic_relation(
        &self,
        operation: OperationContext,
        mut input: NewSemanticRelation,
    ) -> MemoryResult<RelationReceipt> {
        if operation.actor == Actor::Assistant {
            return Err(MemoryError::Unauthorized);
        }
        if input.from == input.to {
            return Err(MemoryError::InvalidInput(
                "a semantic relation requires distinct endpoints".into(),
            ));
        }
        if matches!(
            input.from,
            RecordRef::SemanticRelation(_) | RecordRef::Proposal(_) | RecordRef::ProposalReview(_)
        ) || matches!(
            input.to,
            RecordRef::SemanticRelation(_) | RecordRef::Proposal(_) | RecordRef::ProposalReview(_)
        ) {
            return Err(MemoryError::InvalidInput(
                "semantic relations cannot use another relation as an endpoint".into(),
            ));
        }
        let from_kind = semantic_endpoint_kind(input.from).ok_or_else(|| {
            MemoryError::InvalidInput("unsupported semantic relation endpoint".into())
        })?;
        let to_kind = semantic_endpoint_kind(input.to).ok_or_else(|| {
            MemoryError::InvalidInput("unsupported semantic relation endpoint".into())
        })?;
        validate_relation_endpoint_kinds(input.kind, from_kind, to_kind)?;
        if let Some(qualifier) = input.qualifier.take() {
            input.qualifier = Some(validate_text(qualifier, "relation qualifier")?);
        }
        input.evidence_ids.sort();
        input.evidence_ids.dedup();
        if input.evidence_ids.is_empty() {
            return Err(MemoryError::InvalidInput(
                "a semantic relation requires at least one evidence source".into(),
            ));
        }
        if input.evidence_ids.len() > MAX_EVIDENCE_SOURCES {
            return Err(MemoryError::InvalidInput(format!(
                "a semantic relation cannot cite more than {MAX_EVIDENCE_SOURCES} evidence sources"
            )));
        }
        let digest = self.mutation_digest("create_semantic_relation", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        for endpoint in [input.from, input.to] {
            let (scope, state, _) = self.record_scope_state_revision(endpoint)?;
            if scope != input.scope {
                return Err(MemoryError::ScopeMismatch);
            }
            if state != RecordState::Active {
                return Err(MemoryError::InvalidInput(
                    "semantic relation endpoints must be active".into(),
                ));
            }
        }
        let mut source_classes = Vec::with_capacity(input.evidence_ids.len());
        for evidence_id in &input.evidence_ids {
            let evidence = self
                .inspect_evidence(*evidence_id)?
                .ok_or(MemoryError::SourceUnavailable(*evidence_id))?;
            if evidence.availability.state != RecordState::Active {
                return Err(MemoryError::SourceUnavailable(*evidence_id));
            }
            if evidence.header.scope != input.scope {
                return Err(MemoryError::ScopeMismatch);
            }
            source_classes.push(evidence.header.class);
        }
        validate_relation_activation(operation.actor, &source_classes)?;
        if operation.actor == Actor::User {
            for endpoint in [input.from, input.to] {
                if !self.user_may_activate_endpoint(endpoint)? {
                    return Err(MemoryError::Unauthorized);
                }
            }
        }

        let recorded_at_ms = now_ms();
        let id = RelationId::new();
        let header = SemanticRelationRevisionHeader {
            id,
            revision: 1,
            previous_revision: None,
            from: input.from,
            to: input.to,
            kind: input.kind,
            scope: input.scope,
            evidence_ids: input.evidence_ids.clone(),
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = RelationReceipt {
            id,
            revision: 1,
            state: RecordState::Active,
        };
        let audit = self.new_audit_event(
            operation,
            AuditAction::RelationCreated,
            vec![RecordRef::SemanticRelation(id)],
            recorded_at_ms,
        );

        let mut batch = self.durable_batch();
        self.stage_relation(&mut batch, &header, input.qualifier)?;
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
        Ok(receipt)
    }

    pub fn inspect_semantic_relation(
        &self,
        id: RelationId,
    ) -> MemoryResult<Option<SemanticRelationRecord>> {
        self.inspect_semantic_relation_at(id, None)
    }

    fn inspect_semantic_relation_at(
        &self,
        id: RelationId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<SemanticRelationRecord>> {
        let record = RecordRef::SemanticRelation(id);
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => match self.get_head_rev(record)? {
                Some(r) => (r, true),
                None => return Ok(None),
            },
        };
        let Some(header): Option<SemanticRelationRevisionHeader> = self.get_rev(record, rev)?
        else {
            return if strict {
                Err(MemoryError::Corrupt(format!(
                    "relation {id} is missing revision {rev}"
                )))
            } else {
                Ok(None)
            };
        };
        let payload = if header.state == RecordState::Purged {
            None
        } else {
            get_decoded::<RelationPayload>(&self.payloads, payload_key(record))?
        };
        Ok(Some(SemanticRelationRecord {
            header,
            qualifier: payload
                .as_ref()
                .and_then(|payload| payload.qualifier.clone()),
            payload_available: payload.is_some(),
        }))
    }

    pub fn inspect_entity(&self, id: EntityId) -> MemoryResult<Option<EntityRecord>> {
        self.inspect_entity_at(id, None)
    }

    fn inspect_entity_at(
        &self,
        id: EntityId,
        revision: Option<u64>,
    ) -> MemoryResult<Option<EntityRecord>> {
        let record = RecordRef::Entity(id);
        let (rev, strict) = match revision {
            Some(r) => (r, false),
            None => match self.get_head_rev(record)? {
                Some(r) => (r, true),
                None => return Ok(None),
            },
        };
        let Some(header): Option<EntityRevisionHeader> = self.get_rev(record, rev)? else {
            return if strict {
                Err(MemoryError::Corrupt(format!(
                    "entity {id} is missing revision {rev}"
                )))
            } else {
                Ok(None)
            };
        };
        let payload: Option<EntityPayload> = get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(EntityRecord {
            header,
            canonical_name: payload
                .as_ref()
                .map(|payload| payload.canonical_name.clone()),
            aliases: payload.map_or_else(Vec::new, |payload| payload.aliases),
        }))
    }

    pub fn inspect_proposal(&self, id: ProposalId) -> MemoryResult<Option<ProposalRecord>> {
        let Some(revision) = self.get_head_rev(RecordRef::Proposal(id))? else {
            return Ok(None);
        };
        self.inspect_proposal_revision(id, revision)
    }

    fn inspect_proposal_revision(
        &self,
        id: ProposalId,
        revision: u64,
    ) -> MemoryResult<Option<ProposalRecord>> {
        let record = RecordRef::Proposal(id);
        let Some(header): Option<ProposalRevisionHeader> = self.get_rev(record, revision)? else {
            return Ok(None);
        };
        let payload: Option<ProposalPayload> = get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(ProposalRecord {
            header,
            source_evidence: payload
                .as_ref()
                .map_or_else(Vec::new, |payload| payload.source_evidence.clone()),
            changes: payload.map(|payload| payload.changes),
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
            let revision = decode_u64(&value)?;
            let header = self
                .get_rev(RecordRef::Proposal(id), revision)?
                .ok_or_else(|| {
                    MemoryError::Corrupt(format!(
                        "proposal {id} is missing head revision {revision}"
                    ))
                })?;
            proposals.push(header);
        }
        Ok(proposals)
    }

    /// Pending proposals from a maintained bounded-read index.
    pub fn list_pending_proposals(
        &self,
        limit: usize,
    ) -> MemoryResult<Vec<ProposalRevisionHeader>> {
        self.list_indexed_proposals(IDX_PENDING_PROPOSALS, limit, |h| {
            h.state == RecordState::Active && h.status == ProposalStatus::PendingReview
        })
    }

    /// Proposals requiring an explicit user/operator decision from a maintained
    /// bounded-read index. `Unsupported` reviews are inspect-only and excluded.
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
        self.inspect_proposal_review_revision(pointer.review_case_id, pointer.revision)
    }

    pub fn inspect_proposal_review(
        &self,
        id: ProposalReviewCaseId,
    ) -> MemoryResult<Option<ProposalReviewCase>> {
        let Some(revision) = self.get_head_rev(RecordRef::ProposalReview(id))? else {
            return Ok(None);
        };
        self.inspect_proposal_review_revision(id, revision)
    }

    fn inspect_proposal_review_revision(
        &self,
        id: ProposalReviewCaseId,
        revision: u64,
    ) -> MemoryResult<Option<ProposalReviewCase>> {
        let record = RecordRef::ProposalReview(id);
        let Some(header): Option<ProposalReviewCaseHeader> = self.get_rev(record, revision)? else {
            return Ok(None);
        };
        let payload: Option<ProposalReviewPayload> =
            get_decoded(&self.payloads, payload_key(record))?;
        Ok(Some(ProposalReviewCase {
            header,
            findings: payload.map(|payload| payload.findings),
        }))
    }

    /// Inspect a record through one typed seam, either at its current head or
    /// at an exact durable revision. Unavailable payloads remain unavailable even
    /// when an older structural revision is selected.
    pub fn inspect(
        &self,
        record: RecordRef,
        revision: RevisionSelector,
    ) -> MemoryResult<Option<InspectedRecord>> {
        let rev = match revision {
            RevisionSelector::Head => match self.get_head_rev(record)? {
                Some(rev) => rev,
                None => return Ok(None),
            },
            RevisionSelector::Exact(rev) => rev,
        };
        match record {
            RecordRef::Evidence(id) => self
                .inspect_evidence_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::Evidence)),
            RecordRef::Claim(id) => self
                .inspect_claim_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::Claim)),
            RecordRef::Entity(id) => self
                .inspect_entity_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::Entity)),
            RecordRef::SemanticRelation(id) => self
                .inspect_semantic_relation_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::SemanticRelation)),
            RecordRef::Proposal(id) => self
                .inspect_proposal_revision(id, rev)
                .map(|r| r.map(InspectedRecord::Proposal)),
            RecordRef::ProposalReview(id) => self
                .inspect_proposal_review_revision(id, rev)
                .map(|r| r.map(InspectedRecord::ProposalReview)),
            RecordRef::ArtifactCollection(id) => self
                .inspect_artifact_collection_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::ArtifactCollection)),
            RecordRef::ArtifactSnapshot(id) => self
                .inspect_artifact_snapshot_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::ArtifactSnapshot)),
            RecordRef::ArtifactPassage(id) => self
                .inspect_artifact_passage_at(id, Some(rev))
                .map(|r| r.map(InspectedRecord::ArtifactPassage)),
        }
    }

    /// Durably capture the raw user evidence, then recall against the exact
    /// pre-turn semantic view while the write gate remains held.  The new raw
    /// evidence is explicitly excluded and no concurrent claim/relation write
    /// can enter between capture and case construction.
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
        // Recall persists a case, so it shares the mutation lock.  More
        // importantly, a concurrent purge cannot return content after its
        // immediate-unreadability commit point.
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
        if query.scopes.is_empty() {
            return Err(MemoryError::InvalidInput(
                "recall requires at least one visible scope".into(),
            ));
        }
        if query.scopes.len() > MAX_RECALL_SCOPES {
            return Err(MemoryError::InvalidInput(format!(
                "recall cannot include more than {MAX_RECALL_SCOPES} visible scopes"
            )));
        }
        if let (Some(from), Some(to)) = (query.observed_from_ms, query.observed_to_ms) {
            if from >= to {
                return Err(MemoryError::InvalidInput(
                    "observed time must use a non-empty [from, to) interval".into(),
                ));
            }
        }
        if query.text.len() > MAX_RECALL_QUERY_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "recall query exceeds {MAX_RECALL_QUERY_BYTES} bytes"
            )));
        }
        query.limit = query.limit.min(MAX_RECALL_LIMIT);
        let normalized = normalize_exact(&query.text);
        if normalized.is_empty()
            && query.observed_from_ms.is_none()
            && query.observed_to_ms.is_none()
        {
            return Err(MemoryError::InvalidInput(
                "recall requires lexical text or an observed-time bound".into(),
            ));
        }

        let mut candidates: BTreeMap<RecordRef, CandidateMatch> = BTreeMap::new();
        if !normalized.is_empty() {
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
                    if !candidates.contains_key(&record)
                        && candidates.len() >= MAX_RECALL_CANDIDATES
                    {
                        continue;
                    }
                    candidates.entry(record).or_default().matched_terms += 1;
                }
            }
        } else {
            for record in self.records_in_observed_range(
                query.observed_from_ms,
                query.observed_to_ms,
                MAX_RECALL_CANDIDATES,
                excluded,
            )? {
                candidates.entry(record).or_default();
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
            if !query.scopes.contains(&citation.scope) {
                continue;
            }
            let observed = citation.temporal.observed_at_ms;
            if query.observed_from_ms.is_some_and(|from| observed < from)
                || query.observed_to_ms.is_some_and(|to| observed >= to)
            {
                continue;
            }
            if query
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
                .then_with(|| {
                    right
                        .temporal
                        .observed_at_ms
                        .cmp(&left.temporal.observed_at_ms)
                })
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
                .map(|(rank, citation)| RecallCaseCandidate {
                    record: citation.record,
                    revision: citation.revision,
                    rank: rank as u32,
                    exact_match: citation.exact_match,
                    matched_term_count: citation.matched_term_count,
                })
                .collect(),
            recorded_at_ms: now_ms(),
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

    /// Persist a Dream-produced bundle without activating any semantic record.
    /// The source-job index is unique across operation retries and process
    /// restarts.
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
            let evidence = self
                .inspect_evidence(pin.id)?
                .ok_or(MemoryError::SourceUnavailable(pin.id))?;
            if evidence.availability.revision != pin.revision
                || evidence.availability.state != RecordState::Active
            {
                return Err(MemoryError::SourceUnavailable(pin.id));
            }
            if evidence.header.scope != input.scope {
                return Err(MemoryError::ScopeMismatch);
            }
        }
        for pin in proposal_existing_pins(&input.changes) {
            let (scope, state, revision) = self.record_scope_state_revision(pin.record)?;
            if scope != input.scope {
                return Err(MemoryError::ScopeMismatch);
            }
            if state != RecordState::Active || revision != pin.revision {
                return Err(MemoryError::RevisionConflict {
                    expected: pin.revision,
                    actual: revision,
                });
            }
        }

        let recorded_at_ms = now_ms();
        let id = ProposalId::new();
        let header = ProposalRevisionHeader {
            id,
            revision: 1,
            previous_revision: None,
            source_job_id: input.source_job_id,
            scope: input.scope,
            status: ProposalStatus::PendingReview,
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let payload = ProposalPayload {
            source_evidence: input.source_evidence.clone(),
            changes: input.changes.clone(),
        };
        let receipt = proposal_receipt(&header);
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalSubmitted,
            vec![RecordRef::Proposal(id)],
            recorded_at_ms,
        );

        let mut batch = self.durable_batch();
        self.put_rev(&mut batch, RecordRef::Proposal(id), 1, &header)?;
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
        let mut dependencies = BTreeSet::new();
        dependencies.extend(
            input
                .source_evidence
                .iter()
                .map(|pin| RecordRef::Evidence(pin.id)),
        );
        dependencies.extend(
            proposal_existing_pins(&input.changes)
                .into_iter()
                .map(|pin| pin.record),
        );
        for source in dependencies {
            batch.insert(
                &self.dependencies,
                dependency_key(source, RecordRef::Proposal(id)),
                [],
            );
        }
        self.insert_audit(&mut batch, &audit)?;
        self.insert_operation(&mut batch, operation.id, digest, &receipt)?;
        commit(batch)?;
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
            .ok_or(MemoryError::NotFound(RecordRef::Proposal(
                input.proposal_id,
            )))?;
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
        if input.findings.iter().any(|finding| {
            finding
                .change_index
                .is_some_and(|index| index as usize >= change_count)
        }) {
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
            return Err(MemoryError::ScopeMismatch);
        }
        if input.verdict == ProposalReviewVerdict::Approve && !input.findings.is_empty() {
            return Err(MemoryError::InvalidInput(
                "an approve verdict cannot contain review findings".into(),
            ));
        }
        let allowed_finding_pins: BTreeSet<_> = proposal
            .source_evidence
            .iter()
            .map(|pin| RecordRevisionPin {
                record: RecordRef::Evidence(pin.id),
                revision: pin.revision,
            })
            .chain(
                recall_case
                    .candidates
                    .iter()
                    .map(|candidate| RecordRevisionPin {
                        record: candidate.record,
                        revision: candidate.revision,
                    }),
            )
            .collect();
        for finding in &input.findings {
            for pin in &finding.pins {
                if !allowed_finding_pins.contains(pin) {
                    return Err(MemoryError::InvalidInput(
                        "review finding pins must come from exact proposal evidence or recall case candidates"
                            .into(),
                    ));
                }
                let (scope, _, _) = self.record_scope_state_revision(pin.record)?;
                if scope != proposal.header.scope {
                    return Err(MemoryError::ScopeMismatch);
                }
                self.require_current_pin(*pin)?;
            }
        }

        let status = match input.verdict {
            ProposalReviewVerdict::Approve => ProposalStatus::ReviewedApprove,
            ProposalReviewVerdict::Reject => ProposalStatus::ReviewedReject,
            ProposalReviewVerdict::NeedsUser => ProposalStatus::NeedsUser,
            ProposalReviewVerdict::Unsupported => ProposalStatus::Unsupported,
        };
        let recorded_at_ms = now_ms();
        let proposal_revision = proposal
            .header
            .revision
            .checked_add(1)
            .ok_or_else(|| MemoryError::Corrupt("proposal revision overflow".into()))?;
        let mut proposal_header = proposal.header.clone();
        proposal_header.revision = proposal_revision;
        proposal_header.previous_revision = Some(proposal.header.revision);
        proposal_header.status = status;
        proposal_header.recorded_at_ms = recorded_at_ms;
        proposal_header.operation_id = operation.id;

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
            scope: proposal.header.scope,
            state: RecordState::Active,
            recorded_at_ms,
            operation_id: operation.id,
        };
        let receipt = ProposalReviewReceipt {
            review_case_id: review_id,
            review_revision: 1,
            proposal: proposal_receipt(&proposal_header),
        };
        let mut batch = self.durable_batch();
        self.put_rev(
            &mut batch,
            RecordRef::Proposal(input.proposal_id),
            proposal_revision,
            &proposal_header,
        )?;
        self.put_rev(
            &mut batch,
            RecordRef::ProposalReview(review_id),
            1,
            &review_header,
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
        let mut dependencies = BTreeSet::from([RecordRef::Proposal(input.proposal_id)]);
        dependencies.extend(
            recall_case
                .candidates
                .iter()
                .map(|candidate| candidate.record),
        );
        dependencies.extend(
            input
                .findings
                .iter()
                .flat_map(|finding| finding.pins.iter().map(|pin| pin.record)),
        );
        for source in dependencies {
            batch.insert(
                &self.dependencies,
                dependency_key(source, RecordRef::ProposalReview(review_id)),
                [],
            );
        }
        let audit = self.new_audit_event(
            operation,
            AuditAction::ProposalReviewed,
            vec![
                RecordRef::Proposal(input.proposal_id),
                RecordRef::ProposalReview(review_id),
            ],
            recorded_at_ms,
        );
        self.insert_audit(&mut batch, &audit)?;
        self.insert_operation(&mut batch, operation.id, digest, &receipt)?;
        commit(batch)?;
        Ok(receipt)
    }

    /// Apply or reject a reviewed proposal. Semantic activation requires an
    /// explicit user or operator decision; an assistant can propose and review,
    /// but can never activate.
    pub fn adjudicate_proposal(
        &self,
        operation: OperationContext,
        input: ProposalAdjudication,
    ) -> MemoryResult<ProposalAdjudicationReceipt> {
        validate_adjudication_authority(operation.actor, input.authority)?;
        let digest = self.mutation_digest("adjudicate_proposal", operation.actor, &input)?;
        let _guard = self.write_lock.lock();
        if let Some(receipt) = self.replayed_operation(operation.id, digest)? {
            return Ok(receipt);
        }

        let proposal = self
            .inspect_proposal(input.proposal_id)?
            .ok_or(MemoryError::NotFound(RecordRef::Proposal(
                input.proposal_id,
            )))?;
        if proposal.header.revision != input.expected_proposal_revision {
            return Err(MemoryError::RevisionConflict {
                expected: input.expected_proposal_revision,
                actual: proposal.header.revision,
            });
        }
        let Some(changes) = proposal.changes.clone() else {
            return Err(MemoryError::InvalidInput(
                "proposal payload is unavailable".into(),
            ));
        };
        if proposal.header.status == ProposalStatus::Stale {
            let recorded_at_ms = now_ms();
            let receipt = ProposalAdjudicationReceipt {
                proposal: proposal_receipt(&proposal.header),
                draft_mappings: Vec::new(),
                changed_records: Vec::new(),
            };
            let mut batch = self.durable_batch();
            batch.remove(
                &self.indexes,
                index_id_key(IDX_AWAITING_ADJUDICATION, proposal.header.id.0),
            );
            let audit = self.new_adjudication_audit_event(
                operation,
                vec![RecordRef::Proposal(proposal.header.id)],
                recorded_at_ms,
                &input,
            );
            self.commit_op_with_audit(batch, operation.id, digest, &audit, &receipt)?;
            return Ok(receipt);
        }
        if proposal.header.state != RecordState::Active {
            return Err(MemoryError::InvalidInput(
                "proposal workflow record is unavailable".into(),
            ));
        }

        let review =
            self.inspect_proposal_review(input.review_case_id)?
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
            let recorded_at_ms = now_ms();
            let (next, receipt) = next_proposal_status(
                &proposal.header,
                ProposalStatus::Rejected,
                operation.id,
                recorded_at_ms,
            )?;
            let result = ProposalAdjudicationReceipt {
                proposal: receipt,
                draft_mappings: Vec::new(),
                changed_records: Vec::new(),
            };
            let mut batch = self.durable_batch();
            batch.remove(&self.indexes, index_id_key(IDX_AWAITING_ADJUDICATION, next.id.0));
            self.put_rev(&mut batch, RecordRef::Proposal(next.id), next.revision, &next)?;
            let audit = self.new_adjudication_audit_event(
                operation,
                vec![RecordRef::Proposal(next.id)],
                recorded_at_ms,
                &input,
            );
            self.commit_op_with_audit(batch, operation.id, digest, &audit, &result)?;
            return Ok(result);
        }

        let status_allows_accept = matches!(
            proposal.header.status,
            ProposalStatus::ReviewedApprove | ProposalStatus::NeedsUser
        );
        if !status_allows_accept {
            return Err(MemoryError::InvalidInput(
                "proposal review status does not permit acceptance by this authority".into(),
            ));
        }

        let recall_case = self
            .inspect_recall_case(review.header.recall_case_id)?
            .ok_or_else(|| MemoryError::InvalidInput("pinned recall case is unavailable".into()))?;
        let mut pins_current = review.header.state == RecordState::Active
            && recall_case.revision == review.header.recall_case_revision
            && recall_case.scopes.contains(&proposal.header.scope)
            && review.header.scope == proposal.header.scope;
        let Some(findings) = review.findings.as_ref() else {
            return Err(MemoryError::InvalidInput(
                "review finding payload is unavailable".into(),
            ));
        };
        if review.header.verdict == ProposalReviewVerdict::Approve && !findings.is_empty() {
            return Err(MemoryError::InvalidInput(
                "an approve verdict cannot contain review findings".into(),
            ));
        }
        let allowed_finding_pins: BTreeSet<_> = proposal
            .source_evidence
            .iter()
            .map(|pin| RecordRevisionPin {
                record: RecordRef::Evidence(pin.id),
                revision: pin.revision,
            })
            .chain(
                recall_case
                    .candidates
                    .iter()
                    .map(|candidate| RecordRevisionPin {
                        record: candidate.record,
                        revision: candidate.revision,
                    }),
            )
            .collect();
        for source in &proposal.source_evidence {
            pins_current &= self.evidence_pin_is_current(*source, &proposal.header.scope)?;
        }
        for pin in proposal_existing_pins(&changes) {
            pins_current &= self.record_pin_is_current(pin, &proposal.header.scope)?;
        }
        for candidate in &recall_case.candidates {
            pins_current &= self.record_pin_revision_is_current(RecordRevisionPin {
                record: candidate.record,
                revision: candidate.revision,
            })?;
        }
        for pin in findings.iter().flat_map(|finding| &finding.pins) {
            pins_current &= allowed_finding_pins.contains(pin)
                && self.record_pin_is_current(*pin, &proposal.header.scope)?;
        }
        if !pins_current {
            let recorded_at_ms = now_ms();
            let (next, receipt) = next_proposal_status(
                &proposal.header,
                ProposalStatus::Stale,
                operation.id,
                recorded_at_ms,
            )?;
            let result = ProposalAdjudicationReceipt {
                proposal: receipt,
                draft_mappings: Vec::new(),
                changed_records: Vec::new(),
            };
            let mut batch = self.durable_batch();
            batch.remove(&self.indexes, index_id_key(IDX_AWAITING_ADJUDICATION, next.id.0));
            self.put_rev(&mut batch, RecordRef::Proposal(next.id), next.revision, &next)?;
            let audit = self.new_adjudication_audit_event(
                operation,
                vec![RecordRef::Proposal(next.id)],
                recorded_at_ms,
                &input,
            );
            self.commit_op_with_audit(batch, operation.id, digest, &audit, &result)?;
            return Ok(result);
        }

        let evidence_classes =
            self.proposal_evidence_classes(&proposal.source_evidence, &proposal.header.scope)?;
        validate_proposal_activation(
            operation.actor,
            &proposal.header.scope,
            &changes,
            &evidence_classes,
        )?;
        if operation.actor == Actor::User {
            for pin in proposal_existing_pins(&changes) {
                if !self.user_may_activate_endpoint(pin.record)?
                    && changes.iter().any(|change| {
                        matches!(
                            change,
                            ProposalChange::CreateRelation {
                                from: ProposalEndpoint::Existing(endpoint),
                                ..
                            } if endpoint.record == pin.record
                        ) || matches!(
                            change,
                            ProposalChange::CreateRelation {
                                to: ProposalEndpoint::Existing(endpoint),
                                ..
                            } if endpoint.record == pin.record
                        )
                    })
                {
                    return Err(MemoryError::Unauthorized);
                }
            }
        }

        let mut draft_records = BTreeMap::new();
        for change in &changes {
            let mapping = match change {
                ProposalChange::CreateClaim { draft_id, .. } => {
                    Some((*draft_id, AppliedRecord::Claim(ClaimId::new())))
                }
                ProposalChange::CreateEntity { draft_id, .. } => {
                    Some((*draft_id, AppliedRecord::Entity(EntityId::new())))
                }
                ProposalChange::CreateRelation { draft_id, .. } => Some((
                    *draft_id,
                    AppliedRecord::SemanticRelation(RelationId::new()),
                )),
                ProposalChange::Retract { .. } | ProposalChange::Supersede { .. } => None,
            };
            if let Some((draft_id, record)) = mapping {
                draft_records.insert(draft_id, record);
            }
        }
        let draft_mappings: Vec<_> = draft_records
            .iter()
            .map(|(draft_id, record)| DraftMapping {
                draft_id: *draft_id,
                record: *record,
            })
            .collect();
        let recorded_at_ms = now_ms();
        let mut batch = self.durable_batch();
        batch.remove(
            &self.indexes,
            index_id_key(IDX_AWAITING_ADJUDICATION, proposal.header.id.0),
        );
        let mut changed_records = Vec::new();

        for change in &changes {
            match change {
                ProposalChange::CreateClaim {
                    draft_id,
                    domain,
                    temporal,
                    proposition,
                    evidence_ids,
                } => {
                    let AppliedRecord::Claim(id) = draft_records[draft_id] else {
                        unreachable!("claim draft mapping changed kind")
                    };
                    let header = ClaimRevisionHeader {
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
                    };
                    self.stage_claim(&mut batch, &header, proposition)?;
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
                    let AppliedRecord::Entity(id) = draft_records[draft_id] else {
                        unreachable!("entity draft mapping changed kind")
                    };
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
                    let entity_ref = RecordRef::Entity(id);
                    self.put_rev(&mut batch, entity_ref, 1, &header)?;
                    batch.insert(
                        &self.payloads,
                        payload_key(entity_ref),
                        encode(&EntityPayload {
                            canonical_name: canonical_name.clone(),
                            aliases: aliases.clone(),
                        })?,
                    );
                    for evidence_id in evidence_ids {
                        batch.insert(
                            &self.dependencies,
                            dependency_key(RecordRef::Evidence(*evidence_id), entity_ref),
                            [],
                        );
                    }
                    let indexed_text = entity_index_text(canonical_name, aliases);
                    self.insert_lexical_document(
                        &mut batch,
                        entity_ref,
                        1,
                        proposal.header.scope.clone(),
                        *temporal,
                        &indexed_text,
                    )?;
                    changed_records.push(RecordRevision {
                        record: entity_ref,
                        revision: 1,
                        state: RecordState::Active,
                    });
                }
                ProposalChange::CreateRelation { .. }
                | ProposalChange::Retract { .. }
                | ProposalChange::Supersede { .. } => {}
            }
        }

        for change in &changes {
            let ProposalChange::CreateRelation {
                draft_id,
                from,
                to,
                kind,
                evidence_ids,
                qualifier,
            } = change
            else {
                continue;
            };
            let AppliedRecord::SemanticRelation(id) = draft_records[draft_id] else {
                unreachable!("relation draft mapping changed kind")
            };
            let from = resolve_proposal_endpoint(*from, &draft_records)?;
            let to = resolve_proposal_endpoint(*to, &draft_records)?;
            let header = SemanticRelationRevisionHeader {
                id,
                revision: 1,
                previous_revision: None,
                from,
                to,
                kind: *kind,
                scope: proposal.header.scope.clone(),
                evidence_ids: evidence_ids.clone(),
                state: RecordState::Active,
                recorded_at_ms,
                operation_id: operation.id,
            };
            self.stage_relation(&mut batch, &header, qualifier.clone())?;
            changed_records.push(RecordRevision {
                record: RecordRef::SemanticRelation(id),
                revision: 1,
                state: RecordState::Active,
            });
        }

        let mutation_targets: BTreeSet<_> = changes
            .iter()
            .filter_map(|change| match change {
                ProposalChange::Retract { target } | ProposalChange::Supersede { target, .. } => {
                    Some(target.record)
                }
                _ => None,
            })
            .collect();
        let workflow_records = BTreeSet::from([
            RecordRef::Proposal(input.proposal_id),
            RecordRef::ProposalReview(input.review_case_id),
        ]);
        let mut invalidated_seen = BTreeSet::new();
        for change in &changes {
            let (target, state, replacement) = match change {
                ProposalChange::Retract { target } => (*target, RecordState::Retracted, None),
                ProposalChange::Supersede {
                    target,
                    replacement,
                } => (*target, RecordState::Superseded, Some(*replacement)),
                _ => continue,
            };
            let dependencies = self.active_dependency_closure(target.record)?;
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
                        MemoryError::InvalidInput(
                            "supersession replacement draft is unresolved".into(),
                        )
                    })?;
                let relation_id = RelationId::new();
                let evidence_ids: Vec<_> =
                    proposal.source_evidence.iter().map(|pin| pin.id).collect();
                let header = SemanticRelationRevisionHeader {
                    id: relation_id,
                    revision: 1,
                    previous_revision: None,
                    from,
                    to: target.record,
                    kind: RelationKind::Supersedes,
                    scope: proposal.header.scope.clone(),
                    evidence_ids: evidence_ids.clone(),
                    state: RecordState::Active,
                    recorded_at_ms,
                    operation_id: operation.id,
                };
                self.stage_relation(&mut batch, &header, None)?;
                changed_records.push(RecordRevision {
                    record: RecordRef::SemanticRelation(relation_id),
                    revision: 1,
                    state: RecordState::Active,
                });
            }
            for dependency in dependencies {
                if workflow_records.contains(&dependency.record)
                    || mutation_targets.contains(&dependency.record)
                    || !invalidated_seen.insert(dependency.record)
                {
                    continue;
                }
                let changed = self.append_state_revision(
                    &mut batch,
                    dependency.record,
                    dependency.expected_revision,
                    RecordState::Unsupported,
                    operation.id,
                    recorded_at_ms,
                )?;
                self.remove_lexical_document(&mut batch, dependency.record)?;
                changed_records.push(changed);
            }
        }

        let (next, proposal_receipt) = next_proposal_status(
            &proposal.header,
            ProposalStatus::Applied,
            operation.id,
            recorded_at_ms,
        )?;
        self.put_rev(&mut batch, RecordRef::Proposal(next.id), next.revision, &next)?;
        let result = ProposalAdjudicationReceipt {
            proposal: proposal_receipt,
            draft_mappings,
            changed_records,
        };
        let mut subjects = vec![RecordRef::Proposal(next.id)];
        subjects.extend(result.changed_records.iter().map(|entry| entry.record));
        let audit = self.new_adjudication_audit_event(operation, subjects, recorded_at_ms, &input);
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
            (RecallFeedbackKind::MissingExpectedRecord, None) => {}
            (_, None) => {
                return Err(MemoryError::InvalidInput(
                    "candidate-specific recall feedback requires a candidate".into(),
                ));
            }
            (_, Some(_)) => {}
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
            if !recall_case.candidates.iter().any(|pinned| {
                pinned.record == candidate.record && pinned.revision == candidate.revision
            }) {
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
            recorded_at_ms: now_ms(),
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
            input
                .candidate
                .map_or_else(Vec::new, |pin| vec![pin.record]),
            feedback.recorded_at_ms,
        );
        self.commit_op_with_audit(batch, operation.id, digest, &audit, &feedback)?;
        Ok(feedback)
    }

    pub fn inspect_recall_feedback(
        &self,
        id: RecallFeedbackId,
    ) -> MemoryResult<Option<RecallFeedback>> {
        get_decoded(&self.indexes, index_id_key(IDX_RECALL_FEEDBACK, id.0))
    }

    pub fn preview_purge(&self, actor: Actor, target: RecordRef) -> MemoryResult<PurgePreview> {
        if actor != Actor::Operator {
            return Err(MemoryError::Unauthorized);
        }
        let _guard = self.write_lock.lock();
        let issued_at_ms = now_ms();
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
        let current_time_ms = now_ms();
        if current_time_ms < preview.issued_at_ms {
            return Err(MemoryError::PurgePreviewNotYetValid {
                issued_at_ms: preview.issued_at_ms,
                now_ms: current_time_ms,
            });
        }
        if current_time_ms >= preview.expires_at_ms {
            return Err(MemoryError::PurgePreviewExpired {
                expires_at_ms: preview.expires_at_ms,
                now_ms: current_time_ms,
            });
        }
        if preview.issued_at_ms.checked_add(PURGE_PREVIEW_TTL_MS) != Some(preview.expires_at_ms)
            || self.build_purge_preview_at(
                preview.target,
                preview.issued_at_ms,
                preview.expires_at_ms,
            )? != preview
        {
            return Err(MemoryError::StalePurgePreview);
        }

        let recorded_at_ms = now_ms();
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
            let (_, state, actual_revision) =
                self.record_scope_state_revision(dependency.record)?;
            if actual_revision != dependency.expected_revision {
                return Err(MemoryError::RevisionConflict {
                    expected: dependency.expected_revision,
                    actual: actual_revision,
                });
            }
            if state == RecordState::Active {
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
            recorded_at_ms,
        );
        self.insert_audit(&mut batch, &audit)?;
        self.insert_operation(&mut batch, operation.id, digest, &receipt)?;
        commit(batch)?;
        Ok(receipt)
    }

    pub fn audit_events(&self, limit: usize) -> MemoryResult<Vec<AuditEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        for item in self.audit.iter() {
            let (_, value) = item.map_err(storage_error)?;
            events.push(decode(&value)?);
            if events.len() == limit {
                break;
            }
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
        let bytes = encode(&DigestInput {
            mutation,
            actor,
            input,
        })?;
        Ok(*blake3::keyed_hash(&self.digest_key, &bytes).as_bytes())
    }

    fn artifact_snapshot_mutation_digest(
        &self,
        actor: Actor,
        input: &NewArtifactSnapshot,
    ) -> MemoryResult<[u8; 32]> {
        #[derive(Serialize)]
        struct Metadata<'a> {
            collection_id: ArtifactCollectionId,
            expected_collection_revision: u64,
            temporal: TemporalFacts,
            media_type: &'a str,
        }
        let metadata = encode(&Metadata {
            collection_id: input.collection_id,
            expected_collection_revision: input.expected_collection_revision,
            temporal: input.temporal,
            media_type: &input.media_type,
        })?;
        let mut hasher = blake3::Hasher::new_keyed(&self.digest_key);
        update_framed_digest(&mut hasher, b"import_artifact_snapshot");
        update_framed_digest(&mut hasher, &[actor_tag(actor)]);
        update_framed_digest(&mut hasher, &metadata);
        update_framed_digest(&mut hasher, &input.bytes);
        Ok(*hasher.finalize().as_bytes())
    }

    fn replayed_operation<T: DeserializeOwned>(
        &self,
        id: OperationId,
        digest: [u8; 32],
    ) -> MemoryResult<Option<T>> {
        let Some(stored): Option<StoredOperation> = get_decoded(&self.operations, id_key(id.0))?
        else {
            return Ok(None);
        };
        if stored.digest != digest {
            return Err(MemoryError::OperationConflict(id));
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
        batch.insert(&self.operations, id_key(id.0), encode(&stored)?);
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
        recorded_at_ms: i64,
    ) -> AuditEvent {
        AuditEvent {
            id: AuditEventId::new(),
            era_id: self.era_id,
            operation_id: operation.id,
            actor: operation.actor,
            action,
            subjects,
            adjudication: None,
            outcome: AuditOutcome::Committed,
            recorded_at_ms,
        }
    }

    fn new_adjudication_audit_event(
        &self,
        operation: OperationContext,
        subjects: Vec<RecordRef>,
        recorded_at_ms: i64,
        adjudication: &ProposalAdjudication,
    ) -> AuditEvent {
        let mut event = self.new_audit_event(
            operation,
            AuditAction::ProposalAdjudicated,
            subjects,
            recorded_at_ms,
        );
        event.adjudication = Some(AdjudicationAudit {
            decision: adjudication.decision,
            authority: adjudication.authority,
        });
        event
    }

    fn insert_audit(&self, batch: &mut fjall::Batch, event: &AuditEvent) -> MemoryResult<()> {
        batch.insert(&self.audit, audit_key(event), encode(event)?);
        Ok(())
    }

    fn commit_op_with_audit<T: Serialize>(
        &self,
        mut batch: fjall::Batch,
        id: OperationId,
        digest: [u8; 32],
        audit: &AuditEvent,
        receipt: &T,
    ) -> MemoryResult<()> {
        self.insert_audit(&mut batch, audit)?;
        self.insert_operation(&mut batch, id, digest, receipt)?;
        commit(batch)
    }

    fn get_head_rev(&self, record: RecordRef) -> MemoryResult<Option<u64>> {
        self.heads
            .get(record_key(record))
            .map_err(storage_error)?
            .map(|value| decode_u64(&value))
            .transpose()
    }

    fn get_rev<T: DeserializeOwned>(&self, record: RecordRef, revision: u64) -> MemoryResult<Option<T>> {
        get_decoded(&self.revisions, record_rev_key(record, revision))
    }

    fn get_avail<T: DeserializeOwned>(
        &self,
        record: RecordRef,
        revision: u64,
    ) -> MemoryResult<Option<T>> {
        get_decoded(&self.availability, record_rev_key(record, revision))
    }

    fn put_rev<T: Serialize>(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        revision: u64,
        header: &T,
    ) -> MemoryResult<()> {
        batch.insert(&self.revisions, record_rev_key(record, revision), encode(header)?);
        if revision > 0 {
            batch.insert(&self.heads, record_key(record), revision.to_be_bytes());
        }
        Ok(())
    }

    fn put_avail<T: Serialize>(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        revision: u64,
        avail: &T,
    ) -> MemoryResult<()> {
        batch.insert(
            &self.availability,
            record_rev_key(record, revision),
            encode(avail)?,
        );
        batch.insert(&self.heads, record_key(record), revision.to_be_bytes());
        Ok(())
    }

    fn stage_evidence(
        &self,
        batch: &mut fjall::Batch,
        header: &EvidenceHeader,
        text: &str,
    ) -> MemoryResult<()> {
        let record = RecordRef::Evidence(header.id);
        let availability = EvidenceAvailabilityRevision {
            evidence_id: header.id,
            revision: 1,
            state: RecordState::Active,
            recorded_at_ms: header.recorded_at_ms,
            operation_id: header.operation_id,
        };
        self.put_rev(batch, record, 0, header)?;
        self.put_avail(batch, record, 1, &availability)?;
        batch.insert(&self.payloads, payload_key(record), text.as_bytes());
        self.insert_lexical_document(
            batch,
            record,
            1,
            header.scope.clone(),
            header.temporal,
            text,
        )
    }

    fn stage_claim(
        &self,
        batch: &mut fjall::Batch,
        header: &ClaimRevisionHeader,
        proposition: &str,
    ) -> MemoryResult<()> {
        let record = RecordRef::Claim(header.id);
        self.put_rev(batch, record, header.revision, header)?;
        batch.insert(&self.payloads, payload_key(record), proposition.as_bytes());
        for evidence_id in &header.evidence_ids {
            batch.insert(
                &self.dependencies,
                dependency_key(RecordRef::Evidence(*evidence_id), record),
                [],
            );
        }
        self.insert_lexical_document(
            batch,
            record,
            header.revision,
            header.scope.clone(),
            header.temporal,
            proposition,
        )
    }

    fn stage_relation(
        &self,
        batch: &mut fjall::Batch,
        header: &SemanticRelationRevisionHeader,
        qualifier: Option<String>,
    ) -> MemoryResult<()> {
        let record = RecordRef::SemanticRelation(header.id);
        self.put_rev(batch, record, header.revision, header)?;
        batch.insert(
            &self.payloads,
            payload_key(record),
            encode(&RelationPayload { qualifier })?,
        );
        for source in std::iter::once(header.from)
            .chain(std::iter::once(header.to))
            .chain(header.evidence_ids.iter().copied().map(RecordRef::Evidence))
        {
            batch.insert(&self.dependencies, dependency_key(source, record), []);
        }
        Ok(())
    }

    fn insert_lexical_document(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
        revision: u64,
        scope: Scope,
        temporal: TemporalFacts,
        text: &str,
    ) -> MemoryResult<()> {
        // Lexical postings are a bounded, rebuildable projection. Canonical
        // payload authority is not constrained by the index budget: retain the
        // exact payload and deterministically index the first distinct terms.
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
            record,
            revision,
            scope,
            temporal,
            term_hashes,
            exact_hash,
        };
        let key = record_key(record);
        batch.insert(&self.lexical_docs, key, encode(&document)?);
        for term_hash in &document.term_hashes {
            batch.insert(
                &self.lexical_postings,
                posting_key(0x01, term_hash, record),
                [],
            );
        }
        batch.insert(
            &self.lexical_postings,
            posting_key(0x02, &document.exact_hash, record),
            [],
        );
        batch.insert(
            &self.time_index,
            time_key(document.temporal.observed_at_ms, record),
            [],
        );
        Ok(())
    }

    fn remove_lexical_document(
        &self,
        batch: &mut fjall::Batch,
        record: RecordRef,
    ) -> MemoryResult<()> {
        let Some(document): Option<LexicalDocument> =
            get_decoded(&self.lexical_docs, record_key(record))?
        else {
            return Ok(());
        };
        for term_hash in &document.term_hashes {
            batch.remove(&self.lexical_postings, posting_key(0x01, term_hash, record));
        }
        batch.remove(
            &self.lexical_postings,
            posting_key(0x02, &document.exact_hash, record),
        );
        batch.remove(
            &self.time_index,
            time_key(document.temporal.observed_at_ms, record),
        );
        batch.remove(&self.lexical_docs, record_key(record));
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
            if excluded.contains(&record) {
                continue;
            }
            records.push(record);
            if records.len() == MAX_RECALL_CANDIDATES {
                break;
            }
        }
        Ok(records)
    }

    fn records_in_observed_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
        limit: usize,
        excluded: &BTreeSet<RecordRef>,
    ) -> MemoryResult<Vec<RecordRef>> {
        let lower = ordered_time(from_ms.unwrap_or(i64::MIN))
            .to_be_bytes()
            .to_vec();
        let upper = to_ms
            .map(|to| ordered_time(to).to_be_bytes().to_vec())
            .unwrap_or_else(|| vec![0xff; 26]);
        let mut records = Vec::new();
        for item in self.time_index.range(lower..upper).rev() {
            let (key, _) = item.map_err(storage_error)?;
            if key.len() != 25 {
                return Err(MemoryError::Corrupt("invalid observed-time key".into()));
            }
            let record = record_from_key(&key[8..])?;
            if excluded.contains(&record) {
                continue;
            }
            records.push(record);
            if records.len() == limit {
                break;
            }
        }
        Ok(records)
    }

    fn recallable_record(&self, record: RecordRef) -> MemoryResult<Option<RecallCitation>> {
        match record {
            RecordRef::Evidence(id) => {
                let Some(evidence) = self.inspect_evidence(id)? else {
                    return Ok(None);
                };
                if evidence.availability.state != RecordState::Active {
                    return Ok(None);
                }
                if evidence.header.class == EvidenceClass::AssistantUtterance {
                    return Ok(None);
                }
                let Some(text) = evidence.text else {
                    return Ok(None);
                };
                Ok(Some(RecallCitation {
                    record,
                    revision: evidence.availability.revision,
                    scope: evidence.header.scope,
                    temporal: evidence.header.temporal,
                    evidence_ids: vec![id],
                    evidence: vec![RecallEvidenceCitation {
                        id,
                        revision: evidence.availability.revision,
                        class: evidence.header.class,
                        lifecycle: evidence.header.lifecycle,
                        artifact: self.artifact_provenance_for_evidence(id)?,
                    }],
                    text,
                    exact_match: false,
                    matched_term_count: 0,
                }))
            }
            RecordRef::Claim(id) => {
                let Some(claim) = self.inspect_claim(id)? else {
                    return Ok(None);
                };
                if claim.header.state != RecordState::Active {
                    return Ok(None);
                }
                let Some(text) = claim.proposition else {
                    return Ok(None);
                };
                let Some(evidence) = self.recall_evidence_truth(&claim.header.evidence_ids)? else {
                    return Ok(None);
                };
                Ok(Some(RecallCitation {
                    record,
                    revision: claim.header.revision,
                    scope: claim.header.scope,
                    temporal: claim.header.temporal,
                    evidence_ids: claim.header.evidence_ids,
                    evidence,
                    text,
                    exact_match: false,
                    matched_term_count: 0,
                }))
            }
            RecordRef::Entity(id) => {
                let Some(entity) = self.inspect_entity(id)? else {
                    return Ok(None);
                };
                if entity.header.state != RecordState::Active {
                    return Ok(None);
                }
                let Some(text) = entity.canonical_name else {
                    return Ok(None);
                };
                let Some(evidence) = self.recall_evidence_truth(&entity.header.evidence_ids)?
                else {
                    return Ok(None);
                };
                Ok(Some(RecallCitation {
                    record,
                    revision: entity.header.revision,
                    scope: entity.header.scope,
                    temporal: entity.header.temporal,
                    evidence_ids: entity.header.evidence_ids,
                    evidence,
                    text,
                    exact_match: false,
                    matched_term_count: 0,
                }))
            }
            RecordRef::SemanticRelation(_)
            | RecordRef::Proposal(_)
            | RecordRef::ProposalReview(_)
            | RecordRef::ArtifactCollection(_)
            | RecordRef::ArtifactSnapshot(_)
            | RecordRef::ArtifactPassage(_) => Ok(None),
        }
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
        let (_, target_state, expected_revision) = self.record_scope_state_revision(target)?;
        if target_state == RecordState::Purged {
            return Err(MemoryError::InvalidInput(
                "record payload was already purged".into(),
            ));
        }
        let invalidations = self.purge_dependency_closure(target)?;
        let dependency_records: Vec<_> = std::iter::once(target)
            .chain(invalidations.iter().map(|dependency| dependency.record))
            .collect();
        let mut payloads_to_make_unavailable = 0_u32;
        for record in &dependency_records {
            if self
                .payloads
                .get(payload_key(*record))
                .map_err(storage_error)?
                .is_some()
            {
                payloads_to_make_unavailable = payloads_to_make_unavailable
                    .checked_add(1)
                    .ok_or_else(|| MemoryError::InvalidInput("too many purge payloads".into()))?;
            }
        }
        let token_input = PurgeTokenInput {
            era_id: self.era_id,
            target,
            expected_revision,
            payloads_to_make_unavailable,
            issued_at_ms,
            expires_at_ms,
            invalidations: &invalidations,
        };
        let token = self.index_hash(0x04, &encode(&token_input)?);
        Ok(PurgePreview {
            target,
            expected_revision,
            payloads_to_make_unavailable,
            invalidations,
            issued_at_ms,
            expires_at_ms,
            token,
        })
    }

    fn active_dependency_closure(&self, target: RecordRef) -> MemoryResult<Vec<PurgeDependency>> {
        self.dependency_closure(target, false)
    }

    fn purge_dependency_closure(&self, target: RecordRef) -> MemoryResult<Vec<PurgeDependency>> {
        self.dependency_closure(target, true)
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
            let prefix = record_key(source);
            let mut upper = prefix.clone();
            upper.push(0xff);
            for item in self.dependencies.range(prefix.clone()..upper) {
                let (key, _) = item.map_err(storage_error)?;
                if key.len() != prefix.len() + 17 {
                    return Err(MemoryError::Corrupt("invalid dependency key".into()));
                }
                let dependent = record_from_key(&key[prefix.len()..])?;
                if !seen.insert(dependent) {
                    continue;
                }
                let (_, state, revision) = self.record_scope_state_revision(dependent)?;
                // Always keep traversing historical edges. An inactive record
                // can still be the only path to a live descendant, and privacy
                // purge must reach every non-purged descendant.
                queue.push_back(dependent);
                if state == RecordState::Active
                    || (include_inactive && state != RecordState::Purged)
                {
                    dependencies.push(PurgeDependency {
                        record: dependent,
                        expected_revision: revision,
                    });
                }
            }
        }
        dependencies.sort_by_key(|entry| entry.record);
        Ok(dependencies)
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
        let (_, _, actual_revision) = self.record_scope_state_revision(record)?;
        if actual_revision != expected_revision {
            return Err(MemoryError::RevisionConflict {
                expected: expected_revision,
                actual: actual_revision,
            });
        }
        let revision = expected_revision
            .checked_add(1)
            .ok_or_else(|| MemoryError::Corrupt("revision counter overflow".into()))?;
        match record {
            RecordRef::Evidence(id) => {
                let current: EvidenceAvailabilityRevision = self
                    .get_avail(record, expected_revision)?
                    .ok_or_else(|| {
                        MemoryError::Corrupt(format!(
                            "evidence {id} is missing availability revision {expected_revision}"
                        ))
                    })?;
                self.put_avail(
                    batch,
                    record,
                    revision,
                    &EvidenceAvailabilityRevision {
                        evidence_id: current.evidence_id,
                        revision,
                        state,
                        recorded_at_ms,
                        operation_id,
                    },
                )?;
            }
            RecordRef::Claim(_) => {
                let mut next: ClaimRevisionHeader = self
                    .get_rev(record, expected_revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next)?;
            }
            RecordRef::Entity(_) => {
                let mut next: EntityRevisionHeader = self
                    .get_rev(record, expected_revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next)?;
            }
            RecordRef::SemanticRelation(_) => {
                let mut next: SemanticRelationRevisionHeader = self
                    .get_rev(record, expected_revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next)?;
            }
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
                self.put_rev(batch, record, revision, &next)?;
            }
            RecordRef::ProposalReview(_) => {
                let mut next: ProposalReviewCaseHeader = self
                    .get_rev(record, expected_revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                next.revision = revision;
                next.previous_revision = Some(expected_revision);
                next.state = state;
                next.recorded_at_ms = recorded_at_ms;
                next.operation_id = operation_id;
                self.put_rev(batch, record, revision, &next)?;
            }
            RecordRef::ArtifactCollection(id) => {
                self.put_avail(
                    batch,
                    record,
                    revision,
                    &ArtifactAvailabilityRevision {
                        id,
                        revision,
                        state,
                        recorded_at_ms,
                        operation_id,
                    },
                )?;
            }
            RecordRef::ArtifactSnapshot(id) => {
                self.put_avail(
                    batch,
                    record,
                    revision,
                    &ArtifactAvailabilityRevision {
                        id,
                        revision,
                        state,
                        recorded_at_ms,
                        operation_id,
                    },
                )?;
            }
            RecordRef::ArtifactPassage(id) => {
                self.put_avail(
                    batch,
                    record,
                    revision,
                    &ArtifactAvailabilityRevision {
                        id,
                        revision,
                        state,
                        recorded_at_ms,
                        operation_id,
                    },
                )?;
            }
        }
        Ok(RecordRevision {
            record,
            revision,
            state,
        })
    }

    fn record_scope_state_revision(
        &self,
        record: RecordRef,
    ) -> MemoryResult<(Scope, RecordState, u64)> {
        let revision = self
            .get_head_rev(record)?
            .ok_or(MemoryError::NotFound(record))?;
        match record {
            RecordRef::Evidence(id) => {
                let header: EvidenceHeader = self
                    .get_rev(record, 0)?
                    .ok_or(MemoryError::NotFound(record))?;
                let avail: EvidenceAvailabilityRevision =
                    self.get_avail(record, revision)?.ok_or_else(|| {
                        MemoryError::Corrupt(format!(
                            "evidence {id} is missing availability revision {revision}"
                        ))
                    })?;
                Ok((header.scope, avail.state, avail.revision))
            }
            RecordRef::ArtifactCollection(id) => {
                let header: ArtifactCollectionHeader = self
                    .get_rev(record, 0)?
                    .ok_or(MemoryError::NotFound(record))?;
                let avail: ArtifactAvailabilityRevision<ArtifactCollectionId> =
                    self.get_avail(record, revision)?.ok_or_else(|| {
                        MemoryError::Corrupt(format!(
                            "artifact collection {id} is missing revision {revision}"
                        ))
                    })?;
                Ok((header.scope, avail.state, avail.revision))
            }
            RecordRef::ArtifactSnapshot(id) => {
                let header: ArtifactSnapshotHeader = self
                    .get_rev(record, 0)?
                    .ok_or(MemoryError::NotFound(record))?;
                let avail: ArtifactAvailabilityRevision<ArtifactSnapshotId> =
                    self.get_avail(record, revision)?.ok_or_else(|| {
                        MemoryError::Corrupt(format!(
                            "artifact snapshot {id} is missing revision {revision}"
                        ))
                    })?;
                Ok((header.scope, avail.state, avail.revision))
            }
            RecordRef::ArtifactPassage(id) => {
                let header: ArtifactPassageHeader = self
                    .get_rev(record, 0)?
                    .ok_or(MemoryError::NotFound(record))?;
                let avail: ArtifactAvailabilityRevision<ArtifactPassageId> =
                    self.get_avail(record, revision)?.ok_or_else(|| {
                        MemoryError::Corrupt(format!(
                            "artifact passage {id} is missing revision {revision}"
                        ))
                    })?;
                Ok((header.scope, avail.state, avail.revision))
            }
            RecordRef::Claim(_) => {
                let h: ClaimRevisionHeader = self
                    .get_rev(record, revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                Ok((h.scope, h.state, h.revision))
            }
            RecordRef::Entity(_) => {
                let h: EntityRevisionHeader = self
                    .get_rev(record, revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                Ok((h.scope, h.state, h.revision))
            }
            RecordRef::SemanticRelation(_) => {
                let h: SemanticRelationRevisionHeader = self
                    .get_rev(record, revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                Ok((h.scope, h.state, h.revision))
            }
            RecordRef::Proposal(_) => {
                let h: ProposalRevisionHeader = self
                    .get_rev(record, revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                Ok((h.scope, h.state, h.revision))
            }
            RecordRef::ProposalReview(_) => {
                let h: ProposalReviewCaseHeader = self
                    .get_rev(record, revision)?
                    .ok_or(MemoryError::NotFound(record))?;
                Ok((h.scope, h.state, h.revision))
            }
        }
    }

    fn require_current_pin(&self, pin: RecordRevisionPin) -> MemoryResult<()> {
        let (_, state, revision) = self.record_scope_state_revision(pin.record)?;
        if revision != pin.revision {
            return Err(MemoryError::RevisionConflict {
                expected: pin.revision,
                actual: revision,
            });
        }
        if state != RecordState::Active {
            return Err(MemoryError::InvalidInput(
                "pinned record is no longer active".into(),
            ));
        }
        Ok(())
    }

    fn evidence_pin_is_current(
        &self,
        pin: EvidenceRevisionPin,
        scope: &Scope,
    ) -> MemoryResult<bool> {
        let Some(evidence) = self.inspect_evidence(pin.id)? else {
            return Ok(false);
        };
        Ok(evidence.header.scope == *scope
            && evidence.availability.state == RecordState::Active
            && evidence.availability.revision == pin.revision)
    }

    fn record_pin_is_current(&self, pin: RecordRevisionPin, scope: &Scope) -> MemoryResult<bool> {
        match self.record_scope_state_revision(pin.record) {
            Ok((actual_scope, state, revision)) => Ok(actual_scope == *scope
                && state == RecordState::Active
                && revision == pin.revision),
            Err(MemoryError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn record_pin_revision_is_current(&self, pin: RecordRevisionPin) -> MemoryResult<bool> {
        match self.record_scope_state_revision(pin.record) {
            Ok((_, state, revision)) => {
                Ok(state == RecordState::Active && revision == pin.revision)
            }
            Err(MemoryError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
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
                .ok_or(MemoryError::SourceUnavailable(pin.id))?;
            if evidence.header.scope != *scope
                || evidence.availability.state != RecordState::Active
                || evidence.availability.revision != pin.revision
            {
                return Err(MemoryError::SourceUnavailable(pin.id));
            }
            classes.insert(pin.id, evidence.header.class);
        }
        Ok(classes)
    }

    fn user_may_activate_endpoint(&self, record: RecordRef) -> MemoryResult<bool> {
        match record {
            RecordRef::Evidence(id) => Ok(self.inspect_evidence(id)?.is_some_and(|evidence| {
                matches!(
                    evidence.header.class,
                    EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
                )
            })),
            RecordRef::Claim(id) => Ok(self.inspect_claim(id)?.is_some_and(|claim| {
                matches!(
                    claim.header.domain,
                    ClaimDomain::UserProfile
                        | ClaimDomain::UserPreference
                        | ClaimDomain::UserNote
                        | ClaimDomain::SessionContext
                )
            })),
            RecordRef::Entity(id) => Ok(self.inspect_entity(id)?.is_some_and(|entity| {
                entity.header.evidence_ids.iter().all(|evidence_id| {
                    self.inspect_evidence(*evidence_id)
                        .ok()
                        .flatten()
                        .is_some_and(|evidence| {
                            matches!(
                                evidence.header.class,
                                EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
                            )
                        })
                })
            })),
            RecordRef::SemanticRelation(_)
            | RecordRef::Proposal(_)
            | RecordRef::ProposalReview(_)
            | RecordRef::ArtifactCollection(_)
            | RecordRef::ArtifactSnapshot(_)
            | RecordRef::ArtifactPassage(_) => Ok(false),
        }
    }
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

fn semantic_endpoint_kind(record: RecordRef) -> Option<SemanticEndpointKind> {
    match record {
        RecordRef::Evidence(_) => Some(SemanticEndpointKind::Evidence),
        RecordRef::Claim(_) => Some(SemanticEndpointKind::Claim),
        RecordRef::Entity(_) => Some(SemanticEndpointKind::Entity),
        RecordRef::SemanticRelation(_)
        | RecordRef::Proposal(_)
        | RecordRef::ProposalReview(_)
        | RecordRef::ArtifactCollection(_)
        | RecordRef::ArtifactSnapshot(_)
        | RecordRef::ArtifactPassage(_) => None,
    }
}

fn proposal_endpoint_kind(
    endpoint: ProposalEndpoint,
    drafts: &BTreeMap<ProposalDraftId, ProposalDraftKind>,
) -> MemoryResult<SemanticEndpointKind> {
    match endpoint {
        ProposalEndpoint::Existing(pin) => semantic_endpoint_kind(pin.record).ok_or_else(|| {
            MemoryError::InvalidInput(
                "relation endpoints must be evidence, claims, or entities".into(),
            )
        }),
        ProposalEndpoint::Draft(id) => match drafts.get(&id) {
            Some(ProposalDraftKind::Claim) => Ok(SemanticEndpointKind::Claim),
            Some(ProposalDraftKind::Entity) => Ok(SemanticEndpointKind::Entity),
            Some(ProposalDraftKind::Relation) | None => Err(MemoryError::InvalidInput(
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
    let valid = match kind {
        RelationKind::Supports | RelationKind::Contradicts => {
            matches!(
                from,
                SemanticEndpointKind::Evidence | SemanticEndpointKind::Claim
            ) && to == SemanticEndpointKind::Claim
        }
        RelationKind::Supersedes => matches!(
            (from, to),
            (SemanticEndpointKind::Claim, SemanticEndpointKind::Claim)
                | (SemanticEndpointKind::Entity, SemanticEndpointKind::Entity)
        ),
        RelationKind::About => matches!(
            (from, to),
            (SemanticEndpointKind::Entity, SemanticEndpointKind::Evidence)
                | (SemanticEndpointKind::Entity, SemanticEndpointKind::Claim)
                | (SemanticEndpointKind::Evidence, SemanticEndpointKind::Entity)
                | (SemanticEndpointKind::Claim, SemanticEndpointKind::Entity)
        ),
        RelationKind::RefersTo => {
            to == SemanticEndpointKind::Entity
                && matches!(
                    from,
                    SemanticEndpointKind::Evidence
                        | SemanticEndpointKind::Claim
                        | SemanticEndpointKind::Entity
                )
        }
        RelationKind::DerivedFrom => {
            matches!(
                from,
                SemanticEndpointKind::Claim | SemanticEndpointKind::Entity
            )
        }
        RelationKind::CanonicalizesTo => {
            from == SemanticEndpointKind::Entity && to == SemanticEndpointKind::Entity
        }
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

fn validate_adjudication_authority(
    actor: Actor,
    authority: AdjudicationAuthority,
) -> MemoryResult<()> {
    let authorized = matches!(
        (actor, authority),
        (Actor::User, AdjudicationAuthority::ExplicitUser)
            | (Actor::Operator, AdjudicationAuthority::ExplicitOperator)
    );
    if authorized {
        Ok(())
    } else {
        Err(MemoryError::Unauthorized)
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

fn entity_index_text(canonical_name: &str, aliases: &[String]) -> String {
    let extra_bytes: usize = aliases.iter().map(|alias| alias.len() + 1).sum();
    let mut text = String::with_capacity(canonical_name.len() + extra_bytes);
    text.push_str(canonical_name);
    for alias in aliases {
        text.push(' ');
        text.push_str(alias);
    }
    text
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

fn validate_proposal_activation(
    actor: Actor,
    _scope: &Scope,
    changes: &[ProposalChange],
    evidence_classes: &BTreeMap<EvidenceId, EvidenceClass>,
) -> MemoryResult<()> {
    for change in changes {
        let evidence_ids = match change {
            ProposalChange::CreateClaim { evidence_ids, .. }
            | ProposalChange::CreateEntity { evidence_ids, .. }
            | ProposalChange::CreateRelation { evidence_ids, .. } => evidence_ids,
            ProposalChange::Retract { .. } | ProposalChange::Supersede { .. } => continue,
        };
        let classes: Vec<_> = evidence_ids
            .iter()
            .map(|id| {
                evidence_classes.get(id).copied().ok_or_else(|| {
                    MemoryError::InvalidInput("proposed evidence is not pinned".into())
                })
            })
            .collect::<MemoryResult<_>>()?;
        match change {
            ProposalChange::CreateClaim {
                domain,
                evidence_ids,
                ..
            } => {
                for (evidence_id, class) in evidence_ids.iter().zip(classes.iter().copied()) {
                    if !source_is_admissible(class, *domain) {
                        return Err(MemoryError::InadmissibleSource {
                            evidence_id: *evidence_id,
                            class,
                            domain: *domain,
                        });
                    }
                }
                validate_claim_activation(actor, *domain, &classes)?;
            }
            ProposalChange::CreateEntity { .. } => {
                let authorized = match actor {
                    Actor::Assistant => false,
                    Actor::System | Actor::Operator => true,
                    Actor::User => classes.iter().all(|class| {
                        matches!(
                            class,
                            EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
                        )
                    }),
                };
                if !authorized {
                    return Err(MemoryError::Unauthorized);
                }
            }
            ProposalChange::CreateRelation { .. } => {
                validate_relation_activation(actor, &classes)?;
            }
            ProposalChange::Retract { .. } | ProposalChange::Supersede { .. } => unreachable!(),
        }
    }
    if changes
        .iter()
        .any(|change| matches!(change, ProposalChange::Supersede { .. }))
    {
        let classes: Vec<_> = evidence_classes.values().copied().collect();
        validate_relation_activation(actor, &classes)?;
    }
    Ok(())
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
    if evidence_ids.is_empty() {
        return Err(MemoryError::InvalidInput(
            "a proposed semantic record requires evidence".into(),
        ));
    }
    if evidence_ids.len() > MAX_EVIDENCE_SOURCES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposed semantic record cannot cite more than {MAX_EVIDENCE_SOURCES} sources"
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
    if input.source_evidence.is_empty() {
        return Err(MemoryError::InvalidInput(
            "a proposal requires at least one pinned evidence source".into(),
        ));
    }
    if input.source_evidence.len() > MAX_EVIDENCE_SOURCES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposal cannot pin more than {MAX_EVIDENCE_SOURCES} evidence sources"
        )));
    }
    if input.changes.is_empty() || input.changes.len() > MAX_PROPOSAL_CHANGES {
        return Err(MemoryError::InvalidInput(format!(
            "a proposal must contain 1..={MAX_PROPOSAL_CHANGES} changes"
        )));
    }
    let source_ids: BTreeSet<_> = input.source_evidence.iter().map(|pin| pin.id).collect();
    let mut draft_kinds = BTreeMap::new();
    let mut mutation_targets = BTreeSet::new();
    let mut total_aliases = 0_usize;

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
                *proposition = validate_text(std::mem::take(proposition), "claim proposition")?;
                normalize_evidence_ids(evidence_ids, &source_ids)?;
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
                *canonical_name =
                    validate_text(std::mem::take(canonical_name), "entity canonical name")?;
                if aliases.len() > MAX_ENTITY_ALIASES {
                    return Err(MemoryError::InvalidInput(format!(
                        "an entity cannot have more than {MAX_ENTITY_ALIASES} aliases"
                    )));
                }
                for alias in aliases.iter_mut() {
                    *alias = validate_text(std::mem::take(alias), "entity alias")?;
                }
                aliases.sort();
                aliases.dedup();
                total_aliases = total_aliases.checked_add(aliases.len()).ok_or_else(|| {
                    MemoryError::InvalidInput("proposal total aliases overflow".into())
                })?;
                if total_aliases > MAX_PROPOSAL_ALIASES {
                    return Err(MemoryError::InvalidInput(format!(
                        "proposal cannot contain more than {MAX_PROPOSAL_ALIASES} total aliases"
                    )));
                }
                normalize_evidence_ids(evidence_ids, &source_ids)?;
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
                    *qualifier = Some(validate_text(value, "relation qualifier")?);
                }
                normalize_evidence_ids(evidence_ids, &source_ids)?;
                Some((*draft_id, ProposalDraftKind::Relation))
            }
            ProposalChange::Retract { target } => {
                if !mutation_targets.insert(target.record) {
                    return Err(MemoryError::InvalidInput(
                        "a proposal cannot mutate one target more than once".into(),
                    ));
                }
                None
            }
            ProposalChange::Supersede { target, .. } => {
                if !mutation_targets.insert(target.record) {
                    return Err(MemoryError::InvalidInput(
                        "a proposal cannot mutate one target more than once".into(),
                    ));
                }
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

    for change in &input.changes {
        match change {
            ProposalChange::CreateRelation { from, to, kind, .. } => {
                let from_kind = proposal_endpoint_kind(*from, &draft_kinds)?;
                let to_kind = proposal_endpoint_kind(*to, &draft_kinds)?;
                validate_relation_endpoint_kinds(*kind, from_kind, to_kind)?;
            }
            ProposalChange::Retract { target } => {
                if matches!(
                    target.record,
                    RecordRef::Proposal(_) | RecordRef::ProposalReview(_)
                ) {
                    return Err(MemoryError::InvalidInput(
                        "proposal bundles cannot target proposal workflow records".into(),
                    ));
                }
            }
            ProposalChange::Supersede {
                target,
                replacement,
            } => {
                let compatible = matches!(
                    (target.record, draft_kinds.get(replacement)),
                    (RecordRef::Claim(_), Some(ProposalDraftKind::Claim))
                        | (RecordRef::Entity(_), Some(ProposalDraftKind::Entity))
                );
                if !compatible {
                    return Err(MemoryError::InvalidInput(
                        "supersession replacement must be a same-kind claim or entity draft".into(),
                    ));
                }
            }
            ProposalChange::CreateClaim { .. } | ProposalChange::CreateEntity { .. } => {}
        }
    }
    if mutation_targets
        .iter()
        .any(|record| matches!(record, RecordRef::Evidence(id) if source_ids.contains(id)))
    {
        return Err(MemoryError::InvalidInput(
            "a proposal cannot mutate one of its own evidence sources".into(),
        ));
    }
    let endpoint_records: BTreeSet<_> = input
        .changes
        .iter()
        .filter_map(|change| match change {
            ProposalChange::CreateRelation { from, to, .. } => Some([from, to]),
            _ => None,
        })
        .flatten()
        .filter_map(|endpoint| match endpoint {
            ProposalEndpoint::Existing(pin) => Some(pin.record),
            ProposalEndpoint::Draft(_) => None,
        })
        .collect();
    if mutation_targets
        .iter()
        .any(|record| endpoint_records.contains(record))
    {
        return Err(MemoryError::InvalidInput(
            "a proposal cannot mutate an endpoint it also activates".into(),
        ));
    }
    let mut proposal_dependencies: BTreeSet<_> = input
        .source_evidence
        .iter()
        .map(|pin| RecordRef::Evidence(pin.id))
        .collect();
    proposal_dependencies.extend(
        proposal_existing_pins(&input.changes)
            .into_iter()
            .map(|pin| pin.record),
    );
    let mut dependency_edges = proposal_dependencies.len();
    for change in &input.changes {
        let additional = match change {
            ProposalChange::CreateClaim { evidence_ids, .. }
            | ProposalChange::CreateEntity { evidence_ids, .. } => evidence_ids.len(),
            ProposalChange::CreateRelation { evidence_ids, .. } => evidence_ids.len() + 2,
            ProposalChange::Supersede { .. } => input.source_evidence.len() + 2,
            ProposalChange::Retract { .. } => 0,
        };
        dependency_edges = dependency_edges.checked_add(additional).ok_or_else(|| {
            MemoryError::InvalidInput("proposal dependency edges overflow".into())
        })?;
        if dependency_edges > MAX_PROPOSAL_DEPENDENCY_EDGES {
            return Err(MemoryError::InvalidInput(format!(
                "proposal cannot create more than {MAX_PROPOSAL_DEPENDENCY_EDGES} dependency edges"
            )));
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
                for endpoint in [from, to] {
                    if let ProposalEndpoint::Existing(pin) = endpoint {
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

#[derive(Debug, Clone, Copy, Serialize)]
struct RetractMutation {
    record: RecordRef,
    expected_revision: u64,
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

fn validate_text(text: String, field: &str) -> MemoryResult<String> {
    let text = text.trim().to_owned();
    if text.is_empty() {
        return Err(MemoryError::InvalidInput(format!(
            "{field} cannot be empty"
        )));
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(MemoryError::InvalidInput(format!(
            "{field} exceeds {MAX_TEXT_BYTES} bytes"
        )));
    }
    Ok(text)
}

fn validate_exact_evidence_text(text: String, field: &str) -> MemoryResult<String> {
    if text.trim().is_empty() {
        return Err(MemoryError::InvalidInput(format!(
            "{field} cannot be empty"
        )));
    }
    if text.len() > MAX_EVIDENCE_TEXT_BYTES {
        return Err(MemoryError::InvalidInput(format!(
            "{field} exceeds {MAX_EVIDENCE_TEXT_BYTES} bytes"
        )));
    }
    Ok(text)
}

fn require_artifact_actor(actor: Actor) -> MemoryResult<()> {
    if matches!(actor, Actor::User | Actor::System | Actor::Operator) {
        Ok(())
    } else {
        Err(MemoryError::Unauthorized)
    }
}

fn require_active_revision(
    state: RecordState,
    actual_revision: u64,
    expected_revision: u64,
) -> MemoryResult<()> {
    if actual_revision != expected_revision {
        return Err(MemoryError::RevisionConflict {
            expected: expected_revision,
            actual: actual_revision,
        });
    }
    if state != RecordState::Active {
        return Err(MemoryError::InvalidInput(
            "artifact parent is not active".into(),
        ));
    }
    Ok(())
}

fn validate_exact_bounded_text(
    text: String,
    field: &str,
    max_bytes: usize,
) -> MemoryResult<String> {
    if text.trim().is_empty() {
        return Err(MemoryError::InvalidInput(format!(
            "{field} cannot be empty"
        )));
    }
    if text.len() > max_bytes {
        return Err(MemoryError::InvalidInput(format!(
            "{field} exceeds {max_bytes} bytes"
        )));
    }
    Ok(text)
}

fn validate_artifact_range(range: ArtifactRange, field: &str) -> MemoryResult<()> {
    if range.start >= range.end_exclusive {
        return Err(MemoryError::InvalidInput(format!(
            "{field} must be a non-empty [start, end) range"
        )));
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
        passage.text = validate_exact_bounded_text(
            std::mem::take(&mut passage.text),
            "artifact passage text",
            MAX_TEXT_BYTES,
        )?;
        aggregate = aggregate.checked_add(passage.text.len()).ok_or_else(|| {
            MemoryError::InvalidInput("artifact passage byte count overflow".into())
        })?;
        if aggregate > MAX_ARTIFACT_PASSAGE_BATCH_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "artifact passage batch exceeds {MAX_ARTIFACT_PASSAGE_BATCH_BYTES} text bytes"
            )));
        }
        if previous_ordinal.is_some_and(|ordinal| ordinal >= passage.locator.ordinal) {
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
            if let Some(range) = range {
                validate_artifact_range(range, field)?;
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

fn insert_bidirectional_dependency(
    batch: &mut fjall::Batch,
    dependencies: &PartitionHandle,
    first: RecordRef,
    second: RecordRef,
) {
    batch.insert(dependencies, dependency_key(first, second), []);
    batch.insert(dependencies, dependency_key(second, first), []);
}

fn actor_tag(actor: Actor) -> u8 {
    match actor {
        Actor::User => 0x01,
        Actor::Assistant => 0x02,
        Actor::System => 0x03,
        Actor::Operator => 0x04,
    }
}

fn update_framed_digest(hasher: &mut blake3::Hasher, value: &[u8]) {
    hasher.update(&(value.len() as u64).to_be_bytes());
    hasher.update(value);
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
        EvidenceClass::ImportedSource => {
            matches!(actor, Actor::User | Actor::System | Actor::Operator)
        }
        EvidenceClass::ToolObservation
        | EvidenceClass::ActionOutcome
        | EvidenceClass::SystemObservation => matches!(actor, Actor::System | Actor::Operator),
        EvidenceClass::ArtifactSnapshot | EvidenceClass::ArtifactPassage => unreachable!(),
        EvidenceClass::AssistantCommitment => matches!(actor, Actor::System | Actor::Operator),
        EvidenceClass::AssistantUtterance => {
            matches!(actor, Actor::Assistant | Actor::System | Actor::Operator)
        }
    };
    if !authorized {
        return Err(MemoryError::Unauthorized);
    }
    if let EvidenceLifecycle::TerminalTurn {
        source_event_id, ..
    } = lifecycle
    {
        if source_event_id.is_empty() || source_event_id.len() > MAX_SOURCE_EVENT_ID_BYTES {
            return Err(MemoryError::InvalidInput(format!(
                "terminal source event ID must contain 1..={MAX_SOURCE_EVENT_ID_BYTES} bytes"
            )));
        }
    }
    let lifecycle_is_valid = match class {
        EvidenceClass::AssistantCommitment => matches!(
            lifecycle,
            EvidenceLifecycle::TerminalTurn {
                status: TerminalTurnStatus::Completed,
                ..
            }
        ),
        EvidenceClass::ToolObservation
        | EvidenceClass::ActionOutcome
        | EvidenceClass::AssistantUtterance => matches!(
            lifecycle,
            EvidenceLifecycle::Direct | EvidenceLifecycle::TerminalTurn { .. }
        ),
        _ => matches!(lifecycle, EvidenceLifecycle::Direct),
    };
    if !lifecycle_is_valid {
        return Err(MemoryError::InvalidInput(
            "evidence class is incompatible with its capture lifecycle".into(),
        ));
    }
    Ok(())
}

fn source_is_admissible(class: EvidenceClass, domain: ClaimDomain) -> bool {
    match class {
        EvidenceClass::UserAssertion => matches!(
            domain,
            ClaimDomain::UserProfile
                | ClaimDomain::UserPreference
                | ClaimDomain::UserNote
                | ClaimDomain::SessionContext
        ),
        EvidenceClass::UserCorrection => matches!(
            domain,
            ClaimDomain::UserProfile
                | ClaimDomain::UserPreference
                | ClaimDomain::UserNote
                | ClaimDomain::ExternalFact
                | ClaimDomain::WorkspaceFact
                | ClaimDomain::SessionContext
        ),
        EvidenceClass::ImportedSource => matches!(
            domain,
            ClaimDomain::ExternalFact | ClaimDomain::WorkspaceFact | ClaimDomain::ArtifactContent
        ),
        EvidenceClass::ToolObservation => matches!(
            domain,
            ClaimDomain::ExternalFact
                | ClaimDomain::WorkspaceFact
                | ClaimDomain::SessionContext
                | ClaimDomain::SystemFact
        ),
        EvidenceClass::ActionOutcome => matches!(
            domain,
            ClaimDomain::ExternalFact
                | ClaimDomain::WorkspaceFact
                | ClaimDomain::SessionContext
                | ClaimDomain::SystemFact
        ),
        EvidenceClass::AssistantCommitment => domain == ClaimDomain::AssistantCommitment,
        EvidenceClass::AssistantUtterance => false,
        EvidenceClass::SystemObservation => {
            matches!(
                domain,
                ClaimDomain::SessionContext | ClaimDomain::SystemFact
            )
        }
        EvidenceClass::ArtifactSnapshot | EvidenceClass::ArtifactPassage => matches!(
            domain,
            ClaimDomain::ArtifactContent | ClaimDomain::ExternalFact | ClaimDomain::WorkspaceFact
        ),
    }
}

fn validate_claim_activation(
    actor: Actor,
    domain: ClaimDomain,
    source_classes: &[EvidenceClass],
) -> MemoryResult<()> {
    let authorized = match actor {
        Actor::Assistant => false,
        Actor::System | Actor::Operator => true,
        Actor::User => {
            matches!(
                domain,
                ClaimDomain::UserProfile
                    | ClaimDomain::UserPreference
                    | ClaimDomain::UserNote
                    | ClaimDomain::SessionContext
            ) && source_classes.iter().all(|class| {
                matches!(
                    class,
                    EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
                )
            })
        }
    };
    if authorized {
        Ok(())
    } else {
        Err(MemoryError::Unauthorized)
    }
}

fn validate_relation_activation(
    actor: Actor,
    source_classes: &[EvidenceClass],
) -> MemoryResult<()> {
    let authorized = match actor {
        Actor::Assistant => false,
        Actor::System | Actor::Operator => true,
        Actor::User => source_classes.iter().all(|class| {
            matches!(
                class,
                EvidenceClass::UserAssertion | EvidenceClass::UserCorrection
            )
        }),
    };
    if authorized {
        Ok(())
    } else {
        Err(MemoryError::Unauthorized)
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
        .map(|value| decode(&value))
        .transpose()
}

fn get_payload(partition: &PartitionHandle, record: RecordRef) -> MemoryResult<Option<String>> {
    partition
        .get(payload_key(record))
        .map_err(storage_error)?
        .map(|value| {
            String::from_utf8(value.to_vec())
                .map_err(|error| MemoryError::Corrupt(error.to_string()))
        })
        .transpose()
}

fn decode_u64(bytes: &[u8]) -> MemoryResult<u64> {
    let bytes: [u8; 8] = bytes
        .try_into()
        .map_err(|_| MemoryError::Corrupt("expected an eight-byte integer".into()))?;
    Ok(u64::from_be_bytes(bytes))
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
    let mut id = [0_u8; 16];
    id.copy_from_slice(&key[1..]);
    let id = Ulid(u128::from_be_bytes(id));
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
    let mut key = record_key(source);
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

fn time_key(observed_at_ms: i64, record: RecordRef) -> Vec<u8> {
    let ordered = ordered_time(observed_at_ms);
    let mut key = Vec::with_capacity(25);
    key.extend_from_slice(&ordered.to_be_bytes());
    key.extend_from_slice(&record_key(record));
    key
}

fn ordered_time(timestamp_ms: i64) -> u64 {
    (timestamp_ms as u64) ^ (1_u64 << 63)
}

fn audit_key(event: &AuditEvent) -> Vec<u8> {
    let ordered = (event.recorded_at_ms as u64) ^ (1_u64 << 63);
    let mut key = Vec::with_capacity(24);
    key.extend_from_slice(&ordered.to_be_bytes());
    key.extend_from_slice(&id_key(event.id.0));
    key
}

fn normalize_exact(input: &str) -> String {
    let mut output = String::new();
    let mut pending_space = false;
    for character in input.chars().flat_map(char::to_lowercase) {
        if character.is_whitespace() {
            pending_space = !output.is_empty();
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            output.push(character);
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
            let token: String = std::mem::take(word).chars().take(128).collect();
            tokens.push(token);
        }
    };
    let flush_cjk = |cjk: &mut Vec<char>, tokens: &mut Vec<String>| {
        for character in cjk.iter() {
            tokens.push(character.to_string());
        }
        for pair in cjk.windows(2) {
            tokens.push(pair.iter().collect());
        }
        cjk.clear();
    };
    for character in input.chars().flat_map(char::to_lowercase) {
        if is_cjk(character) {
            flush_word(&mut word, &mut tokens);
            cjk.push(character);
        } else if character.is_alphanumeric() || (allow_underscore && character == '_') {
            flush_cjk(&mut cjk, &mut tokens);
            word.push(character);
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
    partition: &PartitionHandle,
    outer_store_era_id: &str,
    allow_initialization: bool,
) -> MemoryResult<NativeMetadata> {
    if let Some(metadata) = get_decoded(partition, NATIVE_METADATA_KEY)? {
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
    batch.insert(partition, NATIVE_METADATA_KEY, encode(&metadata)?);
    commit(batch)?;
    Ok(metadata)
}

fn root_contains_only_outer_manifest(root: &Path) -> MemoryResult<bool> {
    let mut entries = fs::read_dir(root).map_err(MemoryError::Io)?;
    let Some(entry) = entries.next() else {
        return Ok(false);
    };
    let entry = entry.map_err(MemoryError::Io)?;
    Ok(entry.file_name() == crate::store_format::STORE_MANIFEST_FILE && entries.next().is_none())
}

fn open_partition(keyspace: &Keyspace, name: &str) -> MemoryResult<PartitionHandle> {
    keyspace
        .open_partition(name, PartitionCreateOptions::default())
        .map_err(|error| MemoryError::Storage(error.to_string()))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_format::{ResetPlan, ResetSafety, STORE_MANIFEST_FILE};
    use std::ops::Deref;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    struct TestDb {
        _parent: tempfile::TempDir,
        root: PathBuf,
        db: Option<MemoryDatabase>,
    }

    impl TestDb {
        fn new() -> Self {
            let parent = tempfile::tempdir().unwrap();
            let root = parent.path().join("memory");
            let db = MemoryDatabase::create(&root).unwrap();
            Self { _parent: parent, root, db: Some(db) }
        }

        fn reopen(&mut self) {
            self.db.take();
            self.db = Some(MemoryDatabase::open(&self.root).unwrap());
        }

        fn into_arc(mut self) -> (tempfile::TempDir, Arc<MemoryDatabase>) {
            let db = Arc::new(self.db.take().unwrap());
            (self._parent, db)
        }

        fn user_ev(&self, at_ms: i64, text: &str) -> EvidenceReceipt {
            self.capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(at_ms),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: text.into(),
                },
            )
            .unwrap()
        }

        fn imported(&self, text: &str) -> EvidenceReceipt {
            self.capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::ImportedSource,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(500),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: text.into(),
                },
            )
            .unwrap()
        }

        fn claim(&self, at_ms: i64, proposition: &str, evidence_ids: Vec<EvidenceId>) -> ClaimReceipt {
            self.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ExternalFact,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(at_ms),
                    proposition: proposition.into(),
                    evidence_ids,
                },
            )
            .unwrap()
        }

        fn relation(
            &self,
            from: RecordRef,
            to: RecordRef,
            kind: RelationKind,
            evidence_ids: Vec<EvidenceId>,
            qualifier: Option<&str>,
        ) -> RelationReceipt {
            self.create_semantic_relation(
                OperationContext::new(Actor::System),
                NewSemanticRelation {
                    from,
                    to,
                    kind,
                    scope: Scope::Personal,
                    evidence_ids,
                    qualifier: qualifier.map(str::to_owned),
                },
            )
            .unwrap()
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
            self.recall(RecallQuery {
                text: text.into(),
                scopes: vec![Scope::Personal],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap()
        }

        fn recall_case_for(&self, text: &str) -> RecallCase {
            let recalled = self.recall_personal(text);
            self.inspect_recall_case(recalled.case_id).unwrap().unwrap()
        }

        fn submit_entity_proposal(&self, source: EvidenceId, name: &str) -> ProposalReceipt {
            self.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: vec![EvidenceRevisionPin { id: source, revision: 1 }],
                    changes: vec![ProposalChange::CreateEntity {
                        draft_id: ProposalDraftId::new(),
                        kind: EntityKind::Concept,
                        temporal: TemporalFacts::observed_at(500),
                        canonical_name: name.into(),
                        aliases: Vec::new(),
                        evidence_ids: vec![source],
                    }],
                },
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

        fn accept_op(
            &self,
            op: OperationContext,
            proposal_id: ProposalId,
            expected_proposal_revision: u64,
            review: &ProposalReviewReceipt,
            expected_review_revision: u64,
        ) -> MemoryResult<ProposalAdjudicationReceipt> {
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
            let collection = self
                .create_artifact_collection(
                    OperationContext::new(Actor::User),
                    NewArtifactCollection { label: "  exact collection label  ".into() },
                )
                .unwrap();
            let snapshot = self
                .import_artifact_snapshot(
                    OperationContext::new(Actor::System),
                    NewArtifactSnapshot {
                        collection_id: collection.id,
                        expected_collection_revision: 1,
                        temporal: TemporalFacts::observed_at(42),
                        media_type: "application/octet-stream".into(),
                        bytes,
                    },
                )
                .unwrap();
            (collection, snapshot)
        }

        fn pass(&self, snapshot: ArtifactSnapshotId, ordinal: u32, text: &str) -> ArtifactPassageBatchReceipt {
            self.create_artifact_passages(
                OperationContext::new(Actor::System),
                NewArtifactPassageBatch {
                    snapshot_id: snapshot,
                    expected_snapshot_revision: 1,
                    passages: vec![NewArtifactPassage { locator: loc(ordinal), text: text.into() }],
                },
            )
            .unwrap()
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
    fn store_lifecycle_lease_reset_plan_and_metadata_safety() {
        assert_eq!(MEMORY_STORE_FORMAT_ID, "mmdb-native-memory-v1");
        let mut t = TestDb::new();
        let first_era = t.era_id();
        t.reopen();
        assert_eq!(t.era_id(), first_era);
        assert!(t.root.join(STORE_MANIFEST_FILE).is_file());
        assert!(!t.root.join("mmdb-native-manifest.json").exists());

        // Exclusive root lease blocks concurrent open and releases on drop.
        assert!(matches!(
            MemoryDatabase::open(&t.root),
            Err(MemoryError::StoreFormat(StoreFormatError::StoreBusy(path)))
                if path == fs::canonicalize(&t.root).unwrap()
        ));
        t.db.take();
        MemoryDatabase::open(&t.root).expect("dropping owner releases root lease");

        // ResetPlan recognizes outer manifest.
        let safety = ResetSafety::new(None, Vec::new()).unwrap();
        let canonical = fs::canonicalize(&t.root).unwrap();
        let plan = ResetPlan::build(
            std::slice::from_ref(&canonical),
            MEMORY_STORE_FORMAT_ID,
            UNIX_EPOCH + Duration::from_secs(1_000),
            Duration::from_secs(600),
            &safety,
        )
        .unwrap();
        assert_eq!(plan.expected_format_id(), MEMORY_STORE_FORMAT_ID);
        assert_eq!(plan.targets().len(), 1);
        assert_eq!(plan.targets()[0].store_era_id().as_str(), first_era.to_string());

        // Existing empty & foreign roots are refused.
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            MemoryDatabase::open(empty.path()),
            Err(MemoryError::StoreFormat(StoreFormatError::MissingManagedMarker(_)))
        ));
        assert!(matches!(
            MemoryDatabase::create(empty.path()),
            Err(MemoryError::StoreAlreadyExists(p)) if p == empty.path()
        ));
        let foreign = tempfile::tempdir().unwrap();
        fs::write(foreign.path().join("legacy.data"), b"legacy").unwrap();
        assert!(matches!(
            MemoryDatabase::open(foreign.path()),
            Err(MemoryError::StoreFormat(StoreFormatError::MissingManagedMarker(_)))
        ));

        // Symlink store roots are refused.
        #[cfg(unix)]
        {
            let linked = t._parent.path().join("linked-memory");
            std::os::unix::fs::symlink(&t.root, &linked).unwrap();
            assert!(matches!(
                MemoryDatabase::open(&linked),
                Err(MemoryError::StoreFormat(StoreFormatError::StoreRootIsNotDirectory(p))) if p == linked
            ));
        }

        // Pristine marker-only root initializes internal metadata once.
        let parent = tempfile::tempdir().unwrap();
        let pristine = parent.path().join("pristine");
        fs::create_dir(&pristine).unwrap();
        let era = StoreEraId::parse(Ulid::new().to_string()).unwrap();
        OuterStoreManifest::new(MEMORY_STORE_FORMAT_ID, era.clone()).unwrap().write_new(&pristine).unwrap();
        let opened = MemoryDatabase::open(&pristine).unwrap();
        assert_eq!(opened.era_id().to_string(), era.as_str());
        drop(opened);
        MemoryDatabase::open(&pristine).unwrap();

        // Exact format mismatch fails before fjall creates any files.
        let mismatch = parent.path().join("wrong-format");
        fs::create_dir(&mismatch).unwrap();
        OuterStoreManifest::new("some-other-format", era).unwrap().write_new(&mismatch).unwrap();
        assert!(matches!(
            MemoryDatabase::open(&mismatch),
            Err(MemoryError::StoreFormat(StoreFormatError::FormatMismatch { expected, found, .. }))
                if expected == MEMORY_STORE_FORMAT_ID && found == "some-other-format"
        ));
        assert_eq!(fs::read_dir(&mismatch).unwrap().count(), 1);
    }

    #[test]
    fn internal_native_metadata_era_mismatch_and_missing_fail_closed() {
        let mut t = TestDb::new();
        t.user_ev(10, "metadata must not rotate");
        t.db.take();

        // Wrong internal era id.
        let ks = Config::new(&t.root).open().unwrap();
        let meta = open_partition(&ks, PART_NATIVE_METADATA).unwrap();
        let wrong = NativeMetadata { store_era_id: Ulid::new().to_string(), digest_key: [7; 32] };
        let mut batch = ks.batch().durability(Some(PersistMode::SyncAll));
        batch.insert(&meta, NATIVE_METADATA_KEY, encode(&wrong).unwrap());
        batch.commit().unwrap();
        drop((meta, ks));
        assert!(matches!(
            MemoryDatabase::open(&t.root),
            Err(MemoryError::StoreEraMismatch { internal, .. }) if internal == wrong.store_era_id
        ));

        // Missing internal metadata in a populated store.
        let ks = Config::new(&t.root).open().unwrap();
        let meta = open_partition(&ks, PART_NATIVE_METADATA).unwrap();
        meta.remove(NATIVE_METADATA_KEY).unwrap();
        ks.persist(PersistMode::SyncAll).unwrap();
        drop((meta, ks));
        assert!(matches!(
            MemoryDatabase::open(&t.root),
            Err(MemoryError::Corrupt(m)) if m.contains("native metadata")
        ));
    }

    #[test]
    fn operational_fingerprint_is_keyed_stable_and_store_specific() {
        let mut first = TestDb::new();
        let second = TestDb::new();
        let fp = first.operational_fingerprint("assistant-memory-ledger", b"same durable input").unwrap();
        assert_eq!(fp, first.operational_fingerprint("assistant-memory-ledger", b"same durable input").unwrap());
        assert_ne!(fp, first.operational_fingerprint("assistant-memory-terminal", b"same durable input").unwrap());
        assert_ne!(fp, second.operational_fingerprint("assistant-memory-ledger", b"same durable input").unwrap());
        first.reopen();
        assert_eq!(fp, first.operational_fingerprint("assistant-memory-ledger", b"same durable input").unwrap());
    }

    #[test]
    fn evidence_preserves_exact_bytes_bounds_and_lexical_term_budget() {
        let t = TestDb::new();
        let exact = "  exact   bytes \n\t prefer_marker  ";
        let receipt = t.user_ev(100, exact);
        assert_eq!(t.inspect_evidence(receipt.id).unwrap().unwrap().text.as_deref(), Some(exact));

        assert!(matches!(
            t.capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "   \n\t ".into(),
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("cannot be empty")
        ));

        // Oversized payload rejected before any durable write.
        let oversized = "x".repeat(MAX_EVIDENCE_TEXT_BYTES + 1);
        assert!(matches!(
            t.capture_evidence(
                OperationContext::new(Actor::User),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: oversized,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains(&MAX_EVIDENCE_TEXT_BYTES.to_string())
        ));
        assert_eq!(t.audit_events(10).unwrap().len(), 1);
        assert!(t.recall_personal("x").citations.is_empty());

        // Over lexical term budget: stores exact text and recalls an indexed prefix.
        let long: String = (0..(MAX_INDEX_TERMS_PER_RECORD + 64))
            .map(|i| format!("prefix_{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(tokenize(&long, true).len() > MAX_INDEX_TERMS_PER_RECORD);
        assert!(long.len() < MAX_EVIDENCE_TEXT_BYTES);
        let long_receipt = t.user_ev(200, &long);
        let recalled = t.recall_personal("prefix_0");
        assert_eq!(recalled.citations.len(), 1);
        assert_eq!(recalled.citations[0].record, RecordRef::Evidence(long_receipt.id));
        assert_eq!(recalled.citations[0].text, long);
    }

    #[test]
    fn evidence_authority_replay_cas_utterances_commitments_and_fanout() {
        let t = TestDb::new();
        let ev_op = OperationContext::new(Actor::User);
        let ev_in = NewEvidence {
            class: EvidenceClass::UserAssertion,
            scope: Scope::Personal,
            temporal: TemporalFacts::observed_at(100),
            lifecycle: EvidenceLifecycle::Direct,
            text: "secret prefer Rust over alternatives".into(),
        };
        let first = t.capture_evidence(ev_op, ev_in.clone()).unwrap();
        assert_eq!(t.capture_evidence(ev_op, ev_in).unwrap(), first);
        assert!(matches!(
            t.capture_evidence(
                ev_op,
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(101),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "different".into(),
                },
            ),
            Err(MemoryError::OperationConflict(id)) if id == ev_op.id
        ));

        // Assistant cannot spoof UserAssertion or directly activate claims/relations; utterances never support claims.
        assert!(matches!(
            t.capture_evidence(
                OperationContext::new(Actor::Assistant),
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "forged".into(),
                },
            ),
            Err(MemoryError::Unauthorized)
        ));
        let sess = Scope::Session(Ulid::new());
        let utterance = t
            .capture_evidence(
                OperationContext::new(Actor::Assistant),
                NewEvidence {
                    class: EvidenceClass::AssistantUtterance,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "I might do that later".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            t.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::SessionContext,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(100),
                    proposition: "from utterance".into(),
                    evidence_ids: vec![utterance.id],
                },
            ),
            Err(MemoryError::InadmissibleSource { evidence_id, .. }) if evidence_id == utterance.id
        ));

        // Commitments require Completed TerminalTurn + AssistantCommitment domain.
        assert!(matches!(
            t.capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::AssistantCommitment,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "direct commitment".into(),
                },
            ),
            Err(MemoryError::InvalidInput(_))
        ));
        assert!(matches!(
            t.capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::ActionOutcome,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::TerminalTurn {
                        source_event_id: "x".repeat(MAX_SOURCE_EVENT_ID_BYTES + 1),
                        status: TerminalTurnStatus::Failed,
                    },
                    text: "oversized source event id".into(),
                },
            ),
            Err(MemoryError::InvalidInput(_))
        ));
        let commitment = t
            .capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::AssistantCommitment,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(200),
                    lifecycle: EvidenceLifecycle::TerminalTurn {
                        source_event_id: "018f5f6e-4f1d-7d8a-9a01-completed".into(),
                        status: TerminalTurnStatus::Completed,
                    },
                    text: "I will send the report".into(),
                },
            )
            .unwrap();
        assert!(matches!(
            t.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::UserPreference,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(200),
                    proposition: "wrong domain".into(),
                    evidence_ids: vec![commitment.id],
                },
            ),
            Err(MemoryError::InadmissibleSource { evidence_id, .. }) if evidence_id == commitment.id
        ));
        let ok_commitment = t
            .create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::AssistantCommitment,
                    scope: sess,
                    temporal: TemporalFacts::observed_at(200),
                    proposition: "send the report".into(),
                    evidence_ids: vec![commitment.id],
                },
            )
            .unwrap();
        assert_eq!(ok_commitment.state, RecordState::Active);

        // UserAssertion cannot directly create an ExternalFact claim; Assistant cannot create claim/relation directly.
        assert!(matches!(
            t.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ExternalFact,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    proposition: "inadmissible user assertion".into(),
                    evidence_ids: vec![first.id],
                },
            ),
            Err(MemoryError::InadmissibleSource { evidence_id, .. }) if evidence_id == first.id
        ));
        let imp = t.imported("prefer Rust proposition");
        assert!(matches!(
            t.create_claim(
                OperationContext::new(Actor::Assistant),
                NewClaim {
                    domain: ClaimDomain::ExternalFact,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    proposition: "unauth".into(),
                    evidence_ids: vec![imp.id],
                },
            ),
            Err(MemoryError::Unauthorized)
        ));
        let c = t.claim(100, "prefer Rust proposition", vec![imp.id]);
        assert!(matches!(
            t.create_semantic_relation(
                OperationContext::new(Actor::Assistant),
                NewSemanticRelation {
                    from: RecordRef::Claim(c.id),
                    to: RecordRef::Evidence(imp.id),
                    kind: RelationKind::Supports,
                    scope: Scope::Personal,
                    evidence_ids: vec![imp.id],
                    qualifier: None,
                },
            ),
            Err(MemoryError::Unauthorized)
        ));

        // Source fanout bound is enforced before source reads.
        let before_events = t.audit_events(100).unwrap().len();
        assert!(matches!(
            t.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ExternalFact,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    proposition: "too many sources".into(),
                    evidence_ids: (0..=MAX_EVIDENCE_SOURCES).map(|_| EvidenceId::new()).collect(),
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("64")
        ));
        assert_eq!(t.audit_events(100).unwrap().len(), before_events);

        // CAS revision check + retraction + content-free audit.
        assert!(matches!(
            t.retract(OperationContext::new(Actor::Operator), RecordRef::Claim(c.id), 99),
            Err(MemoryError::RevisionConflict { expected: 99, actual: 1 })
        ));
        let retracted = t.retract(OperationContext::new(Actor::Operator), RecordRef::Claim(c.id), 1).unwrap();
        assert_eq!(retracted.target.revision, 2);
        assert_eq!(retracted.target.state, RecordState::Retracted);
        let audit_json = serde_json::to_string(&t.audit_events(20).unwrap()).unwrap();
        assert!(!audit_json.contains("prefer Rust"));
        assert!(!audit_json.contains("proposition"));
    }

    #[test]
    fn begin_turn_captures_raw_evidence_but_recalls_the_pre_turn_view() {
        let t = TestDb::new();
        let source = t.imported("source before turn");
        for i in 0..8 {
            t.capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::ToolObservation,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(60 + i),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: format!("race_marker baseline {i}"),
                },
            )
            .unwrap();
        }
        let (_parent, db) = t.into_arc();
        let begin_op = OperationContext::new(Actor::User);
        let db_begin = Arc::clone(&db);
        let begin = thread::spawn(move || {
            db_begin.begin_turn_recall(
                begin_op,
                NewEvidence {
                    class: EvidenceClass::UserAssertion,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "race_marker raw current turn".into(),
                },
                RecallQuery {
                    text: "race_marker".into(),
                    scopes: vec![Scope::Personal],
                    observed_from_ms: None,
                    observed_to_ms: None,
                    valid_at_ms: None,
                    limit: 100,
                },
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !db.audit_events(usize::MAX).unwrap().iter().any(|e| {
            e.operation_id == begin_op.id && e.action == AuditAction::EvidenceCaptured
        }) {
            assert!(Instant::now() < deadline, "begin-turn capture not observed");
            thread::yield_now();
        }

        let db_write = Arc::clone(&db);
        let writer = thread::spawn(move || {
            db_write.create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ExternalFact,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(101),
                    proposition: "race_marker CONCURRENT_WRITE".into(),
                    evidence_ids: vec![source.id],
                },
            )
        });

        let result = begin.join().unwrap().unwrap();
        let concurrent = writer.join().unwrap().unwrap();
        assert!(!result.recall.citations.is_empty());
        assert!(!result
            .recall
            .citations
            .iter()
            .any(|c| c.record == RecordRef::Evidence(result.evidence.id)
                || c.record == RecordRef::Claim(concurrent.id)));
        assert_eq!(db.inspect_evidence(result.evidence.id).unwrap().unwrap().availability.state, RecordState::Active);
    }

    #[test]
    fn semantic_relation_identity_cas_and_endpoint_shapes() {
        let t = TestDb::new();
        let src = t.imported("relation source");
        let c1 = t.claim(500, "first claim", vec![src.id]);
        let c2 = t.claim(500, "second claim", vec![src.id]);

        // Mismatched Supersedes endpoint kinds fail directly and in proposals.
        assert!(matches!(
            t.create_semantic_relation(
                OperationContext::new(Actor::System),
                NewSemanticRelation {
                    from: RecordRef::Claim(c1.id),
                    to: RecordRef::Evidence(src.id),
                    kind: RelationKind::Supersedes,
                    scope: Scope::Personal,
                    evidence_ids: vec![src.id],
                    qualifier: None,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("same-kind")
        ));
        let (cd, ed) = (ProposalDraftId::new(), ProposalDraftId::new());
        assert!(matches!(
            t.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: vec![EvidenceRevisionPin { id: src.id, revision: 1 }],
                    changes: vec![
                        ProposalChange::CreateClaim {
                            draft_id: cd,
                            domain: ClaimDomain::ExternalFact,
                            temporal: TemporalFacts::observed_at(500),
                            proposition: "d claim".into(),
                            evidence_ids: vec![src.id],
                        },
                        ProposalChange::CreateEntity {
                            draft_id: ed,
                            kind: EntityKind::Concept,
                            temporal: TemporalFacts::observed_at(500),
                            canonical_name: "d entity".into(),
                            aliases: Vec::new(),
                            evidence_ids: vec![src.id],
                        },
                        ProposalChange::CreateRelation {
                            draft_id: ProposalDraftId::new(),
                            from: ProposalEndpoint::Draft(cd),
                            to: ProposalEndpoint::Draft(ed),
                            kind: RelationKind::Supersedes,
                            evidence_ids: vec![src.id],
                            qualifier: None,
                        },
                    ],
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("same-kind")
        ));

        let rel = t.relation(RecordRef::Claim(c2.id), RecordRef::Claim(c1.id), RelationKind::Supersedes, vec![src.id], Some("direct support"));
        let before = t.inspect_semantic_relation(rel.id).unwrap().unwrap();
        let retracted = t.retract(OperationContext::new(Actor::Operator), RecordRef::SemanticRelation(rel.id), 1).unwrap();
        assert_eq!(retracted.target.revision, 2);
        let after = t.inspect_semantic_relation(rel.id).unwrap().unwrap();
        assert_eq!((after.header.from, after.header.to, after.header.kind), (before.header.from, before.header.to, before.header.kind));
        assert_eq!(after.qualifier.as_deref(), Some("direct support"));
        assert_eq!(after.header.state, RecordState::Retracted);
    }

    #[test]
    fn remember_correct_retract_and_inspect_user_claims() {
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
        assert!(matches!(
            t.remember_user_claim(
                op,
                RememberUserClaim {
                    domain: ClaimDomain::UserNote,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    evidence_text: "changed".into(),
                    proposition: "changed".into(),
                },
            ),
            Err(MemoryError::OperationConflict(id)) if id == op.id
        ));
        assert!(matches!(
            t.remember_user_claim(
                OperationContext::new(Actor::User),
                RememberUserClaim {
                    domain: ClaimDomain::UserNote,
                    scope: Scope::Personal,
                    temporal: TemporalFacts::observed_at(100),
                    evidence_text: "   ".into(),
                    proposition: "blank".into(),
                },
            ),
            Err(MemoryError::InvalidInput(_))
        ));

        let ev = t.inspect_evidence(rem.evidence.id).unwrap().unwrap();
        let cl = t.inspect_claim(rem.claim.id).unwrap().unwrap();
        assert_eq!((ev.header.class, ev.header.captured_by), (EvidenceClass::UserAssertion, Actor::User));
        assert_eq!((cl.header.domain, cl.header.evidence_ids.clone()), (ClaimDomain::UserNote, vec![rem.evidence.id]));
        assert_eq!(cl.proposition.as_deref(), Some("note_marker exactly"));
        assert_eq!(t.audit_events(20).unwrap().iter().filter(|e| e.operation_id == op.id).count(), 1);
        assert_eq!(t.audit_events(20).unwrap().into_iter().find(|e| e.operation_id == op.id).unwrap().action, AuditAction::UserClaimRemembered);

        // Correct user claim + dependent relation invalidation + audit + CAS + atomic rollback on invalid replacement.
        let src = t.imported("dependent support");
        let dep_rel = t.relation(RecordRef::Evidence(src.id), RecordRef::Claim(rem.claim.id), RelationKind::Supports, vec![src.id], None);
        let corr_op = OperationContext::new(Actor::User);
        let corr = t
            .correct_user_claim(
                corr_op,
                CorrectUserClaim {
                    target: rem.claim.id,
                    expected_revision: 1,
                    temporal: TemporalFacts::observed_at(200),
                    evidence_text: "correction".into(),
                    replacement_proposition: "new_marker".into(),
                },
            )
            .unwrap();
        assert_ne!(corr.replacement.id, rem.claim.id);
        assert_eq!((corr.superseded.state, corr.superseded.revision), (RecordState::Superseded, 2));
        assert_eq!(corr.invalidated.len(), 1);
        let ce = t.inspect_evidence(corr.evidence.id).unwrap().unwrap();
        assert_eq!((ce.header.class, ce.header.captured_by), (EvidenceClass::UserCorrection, Actor::User));
        let old = t.inspect_claim(rem.claim.id).unwrap().unwrap();
        let rep = t.inspect_claim(corr.replacement.id).unwrap().unwrap();
        let sup_edge = t.inspect_semantic_relation(corr.supersedes_relation.id).unwrap().unwrap();
        assert_eq!(old.header.state, RecordState::Superseded);
        assert_eq!((rep.header.domain, rep.header.scope.clone(), rep.header.evidence_ids), (ClaimDomain::UserNote, Scope::Personal, vec![corr.evidence.id]));
        assert_eq!(rep.proposition.as_deref(), Some("new_marker"));
        assert_eq!((sup_edge.header.to, sup_edge.header.kind, sup_edge.header.state), (RecordRef::Claim(rem.claim.id), RelationKind::Supersedes, RecordState::Active));
        assert_eq!(t.inspect_semantic_relation(dep_rel.id).unwrap().unwrap().header.state, RecordState::Unsupported);
        let corr_events: Vec<_> = t.audit_events(20).unwrap().into_iter().filter(|e| e.operation_id == corr_op.id).collect();
        assert_eq!(corr_events.len(), 1);
        assert_eq!(corr_events[0].action, AuditAction::UserClaimCorrected);

        assert!(matches!(
            t.correct_user_claim(
                OperationContext::new(Actor::User),
                CorrectUserClaim {
                    target: rem.claim.id,
                    expected_revision: 1,
                    temporal: TemporalFacts::observed_at(201),
                    evidence_text: "stale".into(),
                    replacement_proposition: "stale".into(),
                },
            ),
            Err(MemoryError::RevisionConflict { expected: 1, actual: 2 })
        ));
        let untouched = t.remember(300, "atomic_target");
        assert!(matches!(
            t.correct_user_claim(
                OperationContext::new(Actor::User),
                CorrectUserClaim {
                    target: untouched.claim.id,
                    expected_revision: 1,
                    temporal: TemporalFacts::observed_at(301),
                    evidence_text: "uncommitted_correction_marker".into(),
                    replacement_proposition: "   ".into(),
                },
            ),
            Err(MemoryError::InvalidInput(_))
        ));
        assert_eq!(t.inspect_claim(untouched.claim.id).unwrap().unwrap().header.state, RecordState::Active);
        assert!(t.recall_personal("uncommitted_correction_marker").citations.is_empty());

        // Generic inspect: Exact(1) vs Head vs missing revision.
        let InspectedRecord::Claim(hist) = t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Exact(1)).unwrap().unwrap() else { panic!() };
        assert_eq!(hist.header.state, RecordState::Active);
        assert_eq!(hist.proposition.as_deref(), Some("note_marker exactly"));
        let InspectedRecord::Claim(head) = t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Head).unwrap().unwrap() else { panic!() };
        assert_eq!(head.header.state, RecordState::Superseded);
        assert!(t.inspect(RecordRef::Claim(rem.claim.id), RevisionSelector::Exact(99)).unwrap().is_none());
    }

    #[test]
    fn generic_retraction_cas_removes_recall_and_invalidates_dependents_once() {
        let t = TestDb::new();
        let src = t.imported("generic_retract_marker");
        let c = t.claim(500, "generic_retract_marker derived", vec![src.id]);
        let r = t.relation(RecordRef::Claim(c.id), RecordRef::Evidence(src.id), RelationKind::DerivedFrom, vec![src.id], None);
        assert!(matches!(
            t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(src.id), 9),
            Err(MemoryError::RevisionConflict { expected: 9, actual: 1 })
        ));
        let receipt = t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(src.id), 1).unwrap();
        assert_eq!((receipt.target.state, receipt.target.revision), (RecordState::Retracted, 2));
        assert_eq!(receipt.invalidated.len(), 2);
        assert_eq!(t.inspect_claim(c.id).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert_eq!(t.inspect_semantic_relation(r.id).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert!(t.recall_personal("generic_retract_marker").citations.is_empty());
        let events = t.audit_events(20).unwrap();
        let retract_ev = events.iter().find(|e| e.action == AuditAction::RecordRetracted).unwrap();
        assert_eq!(retract_ev.subjects.len(), 3);
    }

    #[test]
    fn unicode_lexical_time_range_truth_and_bounds_recall() {
        let t = TestDb::new();
        let earlier = t.user_ev(100, "我喜欢本地记忆系统");
        t.user_ev(300, "稍后的记忆系统记录");
        t.user_ev(150, "Résumé notes");

        let recalled = t
            .recall(RecallQuery {
                text: "记忆系统".into(),
                scopes: vec![Scope::Personal],
                observed_from_ms: Some(0),
                observed_to_ms: Some(200),
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(recalled.citations.len(), 1);
        assert_eq!((recalled.citations[0].record, recalled.citations[0].revision), (RecordRef::Evidence(earlier.id), 1));
        assert!(recalled.citations[0].matched_term_count > 0);
        assert!(t.recall_personal("我喜欢本地记忆系统").citations[0].exact_match);
        assert_eq!(t.recall_personal("RÉSUMÉ").citations[0].text, "Résumé notes");

        let time_only = t
            .recall(RecallQuery {
                text: String::new(),
                scopes: vec![Scope::Personal],
                observed_from_ms: Some(250),
                observed_to_ms: Some(350),
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(time_only.citations.len(), 1);
        assert_eq!(time_only.citations[0].temporal.observed_at_ms, 300);

        // RecallCase stores IDs only, never recalled text.
        let case = t.inspect_recall_case(recalled.case_id).unwrap().unwrap();
        assert_eq!(case.candidates[0].record, RecordRef::Evidence(earlier.id));
        let case_json = serde_json::to_string(&case).unwrap();
        assert!(!case_json.contains("记忆系统") && !case_json.contains("我喜欢") && !case_json.contains("text"));

        // Observed-range candidate limit keeps the newest records; unbounded scopes rejected.
        let ids: Vec<_> = [400, 500, 600].into_iter().map(|ms| t.user_ev(ms, &format!("time {ms}")).id).collect();
        assert_eq!(
            t.records_in_observed_range(Some(350), None, 2, &BTreeSet::new()).unwrap(),
            vec![RecordRef::Evidence(ids[2]), RecordRef::Evidence(ids[1])]
        );
        let scopes = (0..=MAX_RECALL_SCOPES).map(|_| Scope::Session(Ulid::new())).collect();
        assert!(matches!(
            t.recall(RecallQuery {
                text: "bounded".into(),
                scopes,
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 10,
            }),
            Err(MemoryError::InvalidInput(m)) if m.contains("visible scopes")
        ));

        // Typed evidence lifecycle truth hides raw source_event_id and excludes AssistantUtterance.
        let sess = Scope::Session(Ulid::new());
        let raw_id = "run-018f-private-linkage";
        let outcome = t
            .capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::ActionOutcome,
                    scope: sess.clone(),
                    temporal: TemporalFacts::observed_at(100),
                    lifecycle: EvidenceLifecycle::TerminalTurn {
                        source_event_id: raw_id.into(),
                        status: TerminalTurnStatus::Failed,
                    },
                    text: "terminal_truth_marker failed safely".into(),
                },
            )
            .unwrap();
        t.capture_evidence(
            OperationContext::new(Actor::Assistant),
            NewEvidence {
                class: EvidenceClass::AssistantUtterance,
                scope: sess.clone(),
                temporal: TemporalFacts::observed_at(101),
                lifecycle: EvidenceLifecycle::Direct,
                text: "terminal_truth_marker speculative utterance".into(),
            },
        )
        .unwrap();
        let sess_recalled = t
            .recall(RecallQuery {
                text: "terminal_truth_marker".into(),
                scopes: vec![sess],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(sess_recalled.citations.len(), 1);
        let cit = &sess_recalled.citations[0];
        assert_eq!(cit.record, RecordRef::Evidence(outcome.id));
        assert_eq!(cit.evidence[0].class, EvidenceClass::ActionOutcome);
        let EvidenceLifecycleTruth::TerminalTurn { source_event_digest, status } = cit.evidence[0].lifecycle else { panic!() };
        assert_eq!(status, TerminalTurnStatus::Failed);
        assert_ne!(source_event_digest, [0; 32]);
        let stored = t.inspect_evidence(outcome.id).unwrap().unwrap();
        let json = serde_json::to_string(&(stored, cit)).unwrap();
        assert!(!json.contains(raw_id) && json.contains("ActionOutcome") && json.contains("Failed"));
    }

    #[test]
    fn recall_feedback_is_structured_idempotent_validated_and_non_mutating() {
        let t = TestDb::new();
        let rem = t.remember(500, "feedback_marker fact");
        let case = t.recall_case_for("feedback_marker fact");
        let op = OperationContext::new(Actor::Operator);
        let fb_in = NewRecallFeedback {
            recall_case_id: case.id,
            recall_case_revision: case.revision,
            candidate: Some(RecordRevisionPin { record: RecordRef::Claim(rem.claim.id), revision: 1 }),
            kind: RecallFeedbackKind::Irrelevant,
        };
        let fb = t.record_recall_feedback(op, fb_in.clone()).unwrap();
        assert_eq!(t.record_recall_feedback(op, fb_in).unwrap(), fb);
        assert_eq!(t.inspect_recall_feedback(fb.id).unwrap().as_ref(), Some(&fb));
        assert_eq!(t.inspect_claim(rem.claim.id).unwrap().unwrap().header.state, RecordState::Active);

        assert!(matches!(
            t.record_recall_feedback(
                OperationContext::new(Actor::Operator),
                NewRecallFeedback {
                    recall_case_id: case.id,
                    recall_case_revision: case.revision,
                    candidate: Some(RecordRevisionPin { record: RecordRef::Claim(rem.claim.id), revision: 1 }),
                    kind: RecallFeedbackKind::MissingExpectedRecord,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("must not name a candidate")
        ));
        assert!(matches!(
            t.record_recall_feedback(
                OperationContext::new(Actor::Operator),
                NewRecallFeedback {
                    recall_case_id: case.id,
                    recall_case_revision: case.revision,
                    candidate: None,
                    kind: RecallFeedbackKind::Relevant,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("requires a candidate")
        ));
    }

    #[test]
    fn proposal_lifecycle_authority_replay_listing_and_atomic_apply() {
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
                ProposalChange::CreateEntity {
                    draft_id: ed,
                    kind: EntityKind::Person,
                    temporal: TemporalFacts::observed_at(500),
                    canonical_name: "Ada Lovelace proposal_atomic_marker".into(),
                    aliases: vec!["Ada".into()],
                    evidence_ids: vec![src.id],
                },
                ProposalChange::CreateClaim {
                    draft_id: cd,
                    domain: ClaimDomain::ExternalFact,
                    temporal: TemporalFacts::observed_at(500),
                    proposition: "Ada wrote proposal_atomic_marker".into(),
                    evidence_ids: vec![src.id],
                },
                ProposalChange::CreateRelation {
                    draft_id: rd,
                    from: ProposalEndpoint::Draft(ed),
                    to: ProposalEndpoint::Draft(cd),
                    kind: RelationKind::About,
                    evidence_ids: vec![src.id],
                    qualifier: None,
                },
            ],
        };
        let prop = t.submit_proposal(sub_op, bundle.clone()).unwrap();
        assert_eq!(prop.status, ProposalStatus::PendingReview);
        assert_eq!(t.submit_proposal(sub_op, bundle).unwrap(), prop);
        assert!(t.recall_personal("Ada Lovelace").citations.iter().all(|c| !matches!(c.record, RecordRef::Entity(_))));

        let pending_a = t.submit_entity_proposal(src.id, "pending A");
        let pending_b = t.submit_entity_proposal(src.id, "pending B");
        let review = t.approve(&prop, &case);

        // Operator listing & latest review lookup.
        let listed = t.list_proposals(2).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|h| [prop.id, pending_a.id, pending_b.id].contains(&h.id)));
        assert_eq!(
            t.list_pending_proposals(MAX_OPERATOR_LIST_LIMIT + 1).unwrap().into_iter().map(|h| h.id).collect::<BTreeSet<_>>(),
            BTreeSet::from([pending_a.id, pending_b.id])
        );
        assert_eq!(
            t.list_awaiting_adjudication(MAX_OPERATOR_LIST_LIMIT + 1).unwrap().into_iter().map(|h| h.id).collect::<Vec<_>>(),
            vec![prop.id]
        );
        assert_eq!(t.latest_proposal_review(prop.id).unwrap().unwrap().header.id, review.review_case_id);
        assert_eq!(t.inspect_proposal_review(review.review_case_id).unwrap().unwrap().header.proposal_id, prop.id);
        assert!(t.latest_proposal_review(pending_a.id).unwrap().is_none());

        // Assistant/System cannot adjudicate.
        for actor in [Actor::Assistant, Actor::System] {
            assert!(matches!(
                t.accept_op(OperationContext::new(actor), prop.id, review.proposal.revision, &review, review.review_revision),
                Err(MemoryError::Unauthorized)
            ));
        }
        let op = OperationContext::new(Actor::Operator);
        let applied = t.accept_op(op, prop.id, review.proposal.revision, &review, review.review_revision).unwrap();
        assert_eq!(applied.proposal.status, ProposalStatus::Applied);
        assert_eq!(applied.draft_mappings.len(), 3);
        let mapped = |d| applied.draft_mappings.iter().find(|m| m.draft_id == d).unwrap().record;
        let (AppliedRecord::Entity(eid), AppliedRecord::Claim(cid), AppliedRecord::SemanticRelation(rid)) = (mapped(ed), mapped(cd), mapped(rd)) else { panic!() };
        let rel = t.inspect_semantic_relation(rid).unwrap().unwrap();
        assert_eq!((rel.header.from, rel.header.to), (RecordRef::Entity(eid), RecordRef::Claim(cid)));
        assert!(t.recall_personal("Ada Lovelace").citations.iter().any(|c| c.record == RecordRef::Entity(eid)));
        assert!(t.audit_events(usize::MAX).unwrap().iter().any(|e| e.operation_id == op.id));

        // Reopen preserves source_job_id lookup and adjudication operation replay; awaiting_adjudication clears.
        t.reopen();
        assert_eq!(t.proposal_by_source_job(job_id).unwrap().unwrap().header.id, prop.id);
        assert_eq!(t.accept_op(op, prop.id, review.proposal.revision, &review, review.review_revision).unwrap(), applied);

        let purge = t.preview_purge(Actor::Operator, RecordRef::Evidence(src.id)).unwrap();
        assert!(purge.invalidations.iter().any(|d| d.record == RecordRef::Entity(eid)));
        t.commit_purge(OperationContext::new(Actor::Operator), purge).unwrap();
        let unavailable = t.inspect_entity(eid).unwrap().unwrap();
        assert_eq!(unavailable.header.state, RecordState::Unsupported);
        assert!(unavailable.canonical_name.is_none() && unavailable.aliases.is_empty());
    }

    #[test]
    fn proposal_review_findings_budgets_stale_pins_and_purge_during_review() {
        let t = TestDb::new();
        let src = t.imported("review_pin_marker proposal source");
        let other_scope = Scope::Session(Ulid::new());
        let cross_scope = t
            .capture_evidence(
                OperationContext::new(Actor::System),
                NewEvidence {
                    class: EvidenceClass::ImportedSource,
                    scope: other_scope.clone(),
                    temporal: TemporalFacts::observed_at(500),
                    lifecycle: EvidenceLifecycle::Direct,
                    text: "review_pin_marker cross scope".into(),
                },
            )
            .unwrap();
        let recalled = t
            .recall(RecallQuery {
                text: "review_pin_marker".into(),
                scopes: vec![Scope::Personal, other_scope],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap();
        let case = t.inspect_recall_case(recalled.case_id).unwrap().unwrap();
        let unrelated = t.imported("not in pinned recall case");
        let prop = t.submit_entity_proposal(src.id, "review_entity");

        let review = |verdict, code, pin| NewProposalReview {
            proposal_id: prop.id,
            proposal_revision: prop.revision,
            recall_case_id: case.id,
            recall_case_revision: case.revision,
            verdict,
            findings: vec![ProposalReviewFinding { code, change_index: Some(0), pins: vec![pin] }],
        };
        assert!(matches!(
            t.review_proposal(
                OperationContext::new(Actor::Assistant),
                review(ProposalReviewVerdict::NeedsUser, ReviewFindingCode::AmbiguousIdentity, RecordRevisionPin { record: RecordRef::Evidence(unrelated.id), revision: 1 }),
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("proposal evidence or recall case")
        ));
        assert!(matches!(
            t.review_proposal(
                OperationContext::new(Actor::Assistant),
                review(ProposalReviewVerdict::NeedsUser, ReviewFindingCode::ScopeMismatch, RecordRevisionPin { record: RecordRef::Evidence(cross_scope.id), revision: 1 }),
            ),
            Err(MemoryError::ScopeMismatch)
        ));
        assert!(matches!(
            t.review_proposal(
                OperationContext::new(Actor::Assistant),
                review(ProposalReviewVerdict::Approve, ReviewFindingCode::EvidenceInsufficient, RecordRevisionPin { record: RecordRef::Evidence(src.id), revision: 1 }),
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("approve")
        ));

        // Aggregate proposal budgets: encoded bytes, aliases, dependency edges.
        let byte_changes = (0..17)
            .map(|i| ProposalChange::CreateClaim {
                draft_id: ProposalDraftId::new(),
                domain: ClaimDomain::ExternalFact,
                temporal: TemporalFacts::observed_at(500),
                proposition: format!("{i}{}", "x".repeat(MAX_TEXT_BYTES - 2)),
                evidence_ids: vec![src.id],
            })
            .collect();
        assert!(matches!(
            t.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: vec![EvidenceRevisionPin { id: src.id, revision: 1 }],
                    changes: byte_changes,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("encoded bytes")
        ));
        let alias_changes = (0..17)
            .map(|e| ProposalChange::CreateEntity {
                draft_id: ProposalDraftId::new(),
                kind: EntityKind::Concept,
                temporal: TemporalFacts::observed_at(500),
                canonical_name: format!("ent {e}"),
                aliases: (0..MAX_ENTITY_ALIASES).map(|a| format!("alias {e} {a}")).collect(),
                evidence_ids: vec![src.id],
            })
            .collect();
        assert!(matches!(
            t.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: vec![EvidenceRevisionPin { id: src.id, revision: 1 }],
                    changes: alias_changes,
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("total aliases")
        ));
        let edge_sources: Vec<_> = (0..MAX_EVIDENCE_SOURCES).map(|i| t.imported(&format!("edge src {i}")).id).collect();
        assert!(matches!(
            t.submit_proposal(
                OperationContext::new(Actor::Assistant),
                NewProposalBundle {
                    source_job_id: ProposalSourceJobId::new(),
                    scope: Scope::Personal,
                    source_evidence: edge_sources.iter().map(|&id| EvidenceRevisionPin { id, revision: 1 }).collect(),
                    changes: (0..64)
                        .map(|i| ProposalChange::CreateClaim {
                            draft_id: ProposalDraftId::new(),
                            domain: ClaimDomain::ExternalFact,
                            temporal: TemporalFacts::observed_at(500),
                            proposition: format!("edge claim {i}"),
                            evidence_ids: edge_sources.clone(),
                        })
                        .collect(),
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("dependency edges")
        ));

        // Stale recall candidate pin marks acceptance stale with no partial writes.
        let cand = t.imported("lawyer_candidate_marker");
        let cand_case = t.recall_case_for("lawyer_candidate_marker");
        assert_eq!(cand_case.candidates[0].record, RecordRef::Evidence(cand.id));
        let p1 = t.submit_entity_proposal(src.id, "candidate_stale_must_not_apply");
        let r1 = t.approve(&p1, &cand_case);
        t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(cand.id), 1).unwrap();
        let stale_cand = t.accept_op(OperationContext::new(Actor::Operator), p1.id, r1.proposal.revision, &r1, r1.review_revision + 1).unwrap();
        assert_eq!(stale_cand.proposal.status, ProposalStatus::Stale);
        assert!(stale_cand.changed_records.is_empty());
        assert!(t.recall_personal("candidate_stale_must_not_apply").citations.is_empty());

        // Stale source pin prevents apply and records operator audit.
        let stale_src = t.imported("stale source marker");
        let stale_case = t.recall_case_for("stale source marker");
        let p2 = t.submit_entity_proposal(stale_src.id, "must_not_apply_marker");
        let r2 = t.approve(&p2, &stale_case);
        t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(stale_src.id), 1).unwrap();
        let adj_op = OperationContext::new(Actor::Operator);
        let stale_res = t.accept_op(adj_op, p2.id, r2.proposal.revision + 1, &r2, r2.review_revision + 1).unwrap();
        assert_eq!(stale_res.proposal.status, ProposalStatus::Stale);
        assert!(stale_res.draft_mappings.is_empty());
        assert_eq!(
            t.audit_events(usize::MAX).unwrap().into_iter().find(|e| e.operation_id == adj_op.id).unwrap().adjudication,
            Some(AdjudicationAudit { decision: ProposalDecision::Accept, authority: AdjudicationAuthority::ExplicitOperator })
        );
        assert!(t.recall_personal("must_not_apply_marker").citations.is_empty());

        // Purge during review removes proposal + review payloads and blocks accept.
        let purge_src = t.imported("purge_review_marker");
        let purge_case = t.recall_case_for("purge_review_marker");
        let p3 = t.submit_entity_proposal(purge_src.id, "purge_review_entity");
        let r3 = t.approve(&p3, &purge_case);
        let preview = t.preview_purge(Actor::Operator, RecordRef::Evidence(purge_src.id)).unwrap();
        assert!(preview.invalidations.iter().any(|d| d.record == RecordRef::Proposal(p3.id)));
        assert!(preview.invalidations.iter().any(|d| d.record == RecordRef::ProposalReview(r3.review_case_id)));
        t.commit_purge(OperationContext::new(Actor::Operator), preview).unwrap();
        assert!(t.inspect_proposal(p3.id).unwrap().unwrap().changes.is_none());
        assert!(t.inspect_proposal_review(r3.review_case_id).unwrap().unwrap().findings.is_none());
        assert!(matches!(
            t.accept_op(OperationContext::new(Actor::Operator), p3.id, r3.proposal.revision + 1, &r3, r3.review_revision + 1),
            Err(MemoryError::InvalidInput(_))
        ));
    }

    #[test]
    fn purge_preview_expiry_closure_retraction_and_large_fanout() {
        let t = TestDb::new();
        let src = t.imported("secret preference source");
        let c = t.claim(500, "secret preference claim", vec![src.id]);
        let r = t.relation(RecordRef::Claim(c.id), RecordRef::Evidence(src.id), RelationKind::DerivedFrom, vec![src.id], None);

        // Unauthorized purge commit and 10-minute preview expiry.
        assert!(matches!(t.preview_purge(Actor::Assistant, RecordRef::Evidence(src.id)), Err(MemoryError::Unauthorized)));
        let preview = t.preview_purge(Actor::Operator, RecordRef::Evidence(src.id)).unwrap();
        assert_eq!((preview.payloads_to_make_unavailable, preview.invalidations.len()), (3, 2));
        assert_eq!(preview.expires_at_ms - preview.issued_at_ms, PURGE_PREVIEW_TTL_MS);
        let mut expired = preview.clone();
        expired.issued_at_ms = 0;
        expired.expires_at_ms = 1;
        assert!(matches!(
            t.commit_purge(OperationContext::new(Actor::Operator), expired),
            Err(MemoryError::PurgePreviewExpired { .. })
        ));
        assert!(matches!(
            t.commit_purge(OperationContext::new(Actor::Assistant), preview.clone()),
            Err(MemoryError::Unauthorized)
        ));

        let op = OperationContext::new(Actor::Operator);
        let receipt = t.commit_purge(op, preview.clone()).unwrap();
        assert_eq!(t.commit_purge(op, preview).unwrap(), receipt);
        assert_eq!((receipt.target.state, receipt.invalidated.len(), receipt.payloads_made_unavailable), (RecordState::Purged, 2, 3));
        assert_eq!(t.inspect_claim(c.id).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert!(t.inspect_claim(c.id).unwrap().unwrap().proposition.is_none());
        assert_eq!(t.inspect_semantic_relation(r.id).unwrap().unwrap().header.state, RecordState::Unsupported);
        assert!(!t.inspect_semantic_relation(r.id).unwrap().unwrap().payload_available);
        assert!(t.recall_personal("secret preference").citations.is_empty());
        assert!(!serde_json::to_string(&t.audit_events(20).unwrap()).unwrap().contains("secret preference"));

        // Purge after prior retraction removes descendant payloads without double-invalidating.
        let s2 = t.imported("retract then purge");
        let c2 = t.claim(500, "retract then purge claim", vec![s2.id]);
        let r2 = t.relation(RecordRef::Claim(c2.id), RecordRef::Evidence(s2.id), RelationKind::DerivedFrom, vec![s2.id], None);
        let retracted = t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(s2.id), 1).unwrap();
        assert_eq!(retracted.invalidated.len(), 2);
        let p2 = t.preview_purge(Actor::Operator, RecordRef::Evidence(s2.id)).unwrap();
        assert_eq!((p2.expected_revision, p2.invalidations.len(), p2.payloads_to_make_unavailable), (2, 2, 3));
        let pr2 = t.commit_purge(OperationContext::new(Actor::Operator), p2).unwrap();
        assert!(pr2.invalidated.is_empty());
        assert_eq!(pr2.payloads_made_unavailable, 3);
        let c2_rec = t.inspect_claim(c2.id).unwrap().unwrap();
        let r2_rec = t.inspect_semantic_relation(r2.id).unwrap().unwrap();
        assert_eq!((c2_rec.header.state, c2_rec.header.revision), (RecordState::Unsupported, 2));
        assert!(c2_rec.proposition.is_none());
        assert_eq!((r2_rec.header.state, r2_rec.header.revision), (RecordState::Unsupported, 2));
        assert!(!r2_rec.payload_available);

        // Retraction and purge work past 4,096 reverse edges.
        const OLD_LIMIT: usize = 4_096;
        let big_src = t.imported("large privacy fanout source");
        let big_case = t.recall_case_for("large privacy fanout source");
        let mut samples = Vec::new();
        for bundle in 0..33 {
            let changes = (0..MAX_PROPOSAL_CHANGES)
                .map(|i| ProposalChange::CreateClaim {
                    draft_id: ProposalDraftId::new(),
                    domain: ClaimDomain::ExternalFact,
                    temporal: TemporalFacts::observed_at(500),
                    proposition: format!("fanout claim {bundle} {i}"),
                    evidence_ids: vec![big_src.id],
                })
                .collect();
            let p = t
                .submit_proposal(
                    OperationContext::new(Actor::Assistant),
                    NewProposalBundle {
                        source_job_id: ProposalSourceJobId::new(),
                        scope: Scope::Personal,
                        source_evidence: vec![EvidenceRevisionPin { id: big_src.id, revision: 1 }],
                        changes,
                    },
                )
                .unwrap();
            let rev = t.approve(&p, &big_case);
            let app = t.accept_op(OperationContext::new(Actor::Operator), p.id, rev.proposal.revision, &rev, rev.review_revision).unwrap();
            samples.push(app.draft_mappings[0].record);
        }
        let big_ret = t.retract(OperationContext::new(Actor::Operator), RecordRef::Evidence(big_src.id), 1).unwrap();
        assert!(big_ret.invalidated.len() > OLD_LIMIT);
        let big_prev = t.preview_purge(Actor::Operator, RecordRef::Evidence(big_src.id)).unwrap();
        assert!(big_prev.invalidations.len() > OLD_LIMIT && big_prev.payloads_to_make_unavailable > OLD_LIMIT as u32);
        let big_purge = t.commit_purge(OperationContext::new(Actor::Operator), big_prev).unwrap();
        assert!(big_purge.invalidated.is_empty());
        for s in [samples[0], samples[32]] {
            let AppliedRecord::Claim(id) = s else { panic!() };
            assert!(t.inspect_claim(id).unwrap().unwrap().proposition.is_none());
        }
    }

    #[test]
    fn artifact_snapshots_passages_bounds_ordinals_and_provenance() {
        let mut t = TestDb::new();
        let col = t
            .create_artifact_collection(
                OperationContext::new(Actor::User),
                NewArtifactCollection { label: "  exact collection label  ".into() },
            )
            .unwrap();
        assert_eq!(t.inspect_artifact_collection(col.id).unwrap().unwrap().label.as_deref(), Some("  exact collection label  "));

        let snap_op = OperationContext::new(Actor::System);
        let bytes = vec![0, 255, 7, 0, 42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let snap_in = NewArtifactSnapshot {
            collection_id: col.id,
            expected_collection_revision: 1,
            temporal: TemporalFacts::observed_at(42),
            media_type: "application/octet-stream".into(),
            bytes: bytes.clone(),
        };
        let snap = t.import_artifact_snapshot(snap_op, snap_in.clone()).unwrap();
        assert_eq!(t.import_artifact_snapshot(snap_op, snap_in).unwrap(), snap);
        assert!(matches!(
            t.import_artifact_snapshot(
                snap_op,
                NewArtifactSnapshot {
                    collection_id: col.id,
                    expected_collection_revision: 1,
                    temporal: TemporalFacts::observed_at(43),
                    media_type: "application/octet-stream".into(),
                    bytes: vec![1, 2],
                },
            ),
            Err(MemoryError::OperationConflict(id)) if id == snap_op.id
        ));
        let snap_rec = t.inspect_artifact_snapshot(snap.id).unwrap().unwrap();
        assert_eq!(snap_rec.header.byte_len, bytes.len() as u64);
        assert_eq!(snap_rec.header.evidence_id, snap.evidence.id);
        assert_eq!(t.materialize_artifact_snapshot(snap.id).unwrap().unwrap().bytes, bytes);
        assert_eq!(
            t.inspect_evidence(snap.evidence.id).unwrap().unwrap().header.class,
            EvidenceClass::ArtifactSnapshot
        );

        // Passages preserve exact text, locator, provenance, and typed recall citations.
        let p_op = OperationContext::new(Actor::System);
        let batch_in = NewArtifactPassageBatch {
            snapshot_id: snap.id,
            expected_snapshot_revision: 1,
            passages: vec![
                NewArtifactPassage {
                    locator: ArtifactLocator {
                        ordinal: 0,
                        byte_range: Some(ArtifactRange { start: 0, end_exclusive: 10 }),
                        page_range: Some(ArtifactRange { start: 1, end_exclusive: 2 }),
                        time_range_ms: None,
                    },
                    text: "  exact first passage artifact_recall_marker ".into(),
                },
                NewArtifactPassage {
                    locator: ArtifactLocator {
                        ordinal: 1,
                        byte_range: Some(ArtifactRange { start: 10, end_exclusive: 20 }),
                        page_range: None,
                        time_range_ms: Some(ArtifactRange { start: 100, end_exclusive: 200 }),
                    },
                    text: "second passage".into(),
                },
            ],
        };
        let batch = t.create_artifact_passages(p_op, batch_in.clone()).unwrap();
        assert_eq!(t.create_artifact_passages(p_op, batch_in).unwrap(), batch);
        assert_eq!(batch.passages.len(), 2);
        let p0 = t.inspect_artifact_passage(batch.passages[0].id).unwrap().unwrap();
        assert_eq!(p0.text.as_deref(), Some("  exact first passage artifact_recall_marker "));
        assert_eq!((p0.header.collection_id, p0.header.snapshot_id, p0.header.evidence_id, p0.header.locator.ordinal), (col.id, snap.id, batch.passages[0].evidence.id, 0));
        assert_eq!(
            t.artifact_provenance_for_evidence(batch.passages[0].evidence.id).unwrap(),
            Some(ArtifactEvidenceProvenance::Passage {
                collection_id: col.id,
                snapshot_id: snap.id,
                passage_id: batch.passages[0].id,
                locator: p0.header.locator,
            })
        );
        let recalled = t
            .recall(RecallQuery {
                text: "artifact_recall_marker".into(),
                scopes: vec![Scope::Artifact(col.id.0)],
                observed_from_ms: None,
                observed_to_ms: None,
                valid_at_ms: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(recalled.citations[0].evidence[0].artifact, Some(ArtifactEvidenceProvenance::Passage {
            collection_id: col.id,
            snapshot_id: snap.id,
            passage_id: batch.passages[0].id,
            locator: p0.header.locator,
        }));

        // Ordinal uniqueness without partial write + bounds + atomic retry + reopen persistence.
        t.pass(snap.id, 5, "existing ordinal 5");
        let retry_op = OperationContext::new(Actor::System);
        assert!(matches!(
            t.create_artifact_passages(
                retry_op,
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: vec![
                        NewArtifactPassage { locator: loc(4), text: "partial".into() },
                        NewArtifactPassage { locator: loc(5), text: "dup".into() },
                    ],
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("already has passage ordinal 5")
        ));
        assert_eq!(
            t.create_artifact_passages(
                retry_op,
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: vec![NewArtifactPassage { locator: loc(4), text: "valid retry".into() }],
                },
            ).unwrap().passages.len(),
            1
        );
        t.reopen();
        assert!(matches!(
            t.create_artifact_passages(
                OperationContext::new(Actor::System),
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: vec![NewArtifactPassage { locator: loc(4), text: "dup after reopen".into() }],
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("already has passage ordinal 4")
        ));

        // Artifact input bounds before partial write.
        assert!(matches!(
            t.import_artifact_snapshot(
                OperationContext::new(Actor::System),
                NewArtifactSnapshot {
                    collection_id: col.id,
                    expected_collection_revision: 1,
                    temporal: TemporalFacts::observed_at(1),
                    media_type: "application/octet-stream".into(),
                    bytes: vec![0; MAX_ARTIFACT_SNAPSHOT_BYTES + 1],
                },
            ),
            Err(MemoryError::InvalidInput(_))
        ));
        assert!(matches!(
            t.create_artifact_passages(
                OperationContext::new(Actor::System),
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: vec![
                        NewArtifactPassage { locator: loc(9), text: "a".into() },
                        NewArtifactPassage { locator: loc(9), text: "b".into() },
                    ],
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("increasing ordinals")
        ));
        assert!(matches!(
            t.create_artifact_passages(
                OperationContext::new(Actor::System),
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: (0..=MAX_ARTIFACT_PASSAGE_BATCH).map(|o| NewArtifactPassage { locator: loc(100 + o as u32), text: "x".into() }).collect(),
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("passages")
        ));
        assert!(matches!(
            t.create_artifact_passages(
                OperationContext::new(Actor::System),
                NewArtifactPassageBatch {
                    snapshot_id: snap.id,
                    expected_snapshot_revision: 1,
                    passages: (0..129).map(|o| NewArtifactPassage { locator: loc(1000 + o), text: "x".repeat(MAX_TEXT_BYTES) }).collect(),
                },
            ),
            Err(MemoryError::InvalidInput(m)) if m.contains("text bytes")
        ));
        assert_eq!(t.inspect_artifact_snapshot(snap.id).unwrap().unwrap().availability.revision, 1);

        // Generic capture cannot forge artifact evidence.
        for class in [EvidenceClass::ArtifactSnapshot, EvidenceClass::ArtifactPassage] {
            assert!(matches!(
                t.capture_evidence(
                    OperationContext::new(Actor::System),
                    NewEvidence {
                        class,
                        scope: Scope::Artifact(Ulid::new()),
                        temporal: TemporalFacts::observed_at(1),
                        lifecycle: EvidenceLifecycle::Direct,
                        text: "forged".into(),
                    },
                ),
                Err(MemoryError::InvalidInput(m)) if m.contains("first-class artifact API")
            ));
        }

        // Max-size snapshot metadata operations do not materialize the blob.
        let (_mc, max_snap) = t.artifact_fixture(vec![0xa5; MAX_ARTIFACT_SNAPSHOT_BYTES]);
        let meta = t.inspect_artifact_snapshot(max_snap.id).unwrap().unwrap();
        assert_eq!(meta.header.byte_len, MAX_ARTIFACT_SNAPSHOT_BYTES as u64);
        assert!(meta.payload_available);
        t.artifact_snapshot_blobs.remove(id_key(max_snap.id.0)).unwrap();
        t.inspect(RecordRef::ArtifactSnapshot(max_snap.id), RevisionSelector::Head).unwrap().unwrap();
        t.retract(OperationContext::new(Actor::Operator), RecordRef::ArtifactSnapshot(max_snap.id), 1).unwrap();
        let mp = t.preview_purge(Actor::Operator, RecordRef::ArtifactSnapshot(max_snap.id)).unwrap();
        t.commit_purge(OperationContext::new(Actor::Operator), mp).unwrap();
    }

    #[test]
    fn artifact_purge_closures_and_blob_linearization() {
        // Collection purge and passage-evidence purge close derived claims and descendant records.
        let t = TestDb::new();
        let (c1, s1) = t.artifact_fixture(vec![5; 64]);
        let p1 = t.pass(s1.id, 0, "derived lineage").passages.pop().unwrap();
        let scope1 = Scope::Artifact(c1.id.0);
        let cl1 = t
            .create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ArtifactContent,
                    scope: scope1,
                    temporal: TemporalFacts::observed_at(42),
                    proposition: "claim from collection".into(),
                    evidence_ids: vec![p1.evidence.id],
                },
            )
            .unwrap();
        let prev1 = t.preview_purge(Actor::Operator, RecordRef::ArtifactCollection(c1.id)).unwrap();
        assert!(prev1.invalidations.iter().any(|d| d.record == RecordRef::Claim(cl1.id)));
        t.commit_purge(OperationContext::new(Actor::Operator), prev1).unwrap();
        assert!(t.materialize_artifact_snapshot(s1.id).unwrap().is_none());
        assert!(t.inspect_artifact_passage(p1.id).unwrap().unwrap().text.is_none());
        let cl1_after = t.inspect_claim(cl1.id).unwrap().unwrap();
        assert_eq!(cl1_after.header.state, RecordState::Unsupported);
        assert!(cl1_after.proposition.is_none());

        let (c2, s2) = t.artifact_fixture(vec![9; 64]);
        let p2 = t.pass(s2.id, 0, "evidence purge lineage").passages.pop().unwrap();
        let cl2 = t
            .create_claim(
                OperationContext::new(Actor::System),
                NewClaim {
                    domain: ClaimDomain::ArtifactContent,
                    scope: Scope::Artifact(c2.id.0),
                    temporal: TemporalFacts::observed_at(42),
                    proposition: "claim from passage evidence".into(),
                    evidence_ids: vec![p2.evidence.id],
                },
            )
            .unwrap();
        let prev2 = t.preview_purge(Actor::Operator, RecordRef::Evidence(p2.evidence.id)).unwrap();
        assert!(prev2.invalidations.iter().any(|d| d.record == RecordRef::ArtifactPassage(p2.id)));
        assert!(prev2.invalidations.iter().any(|d| d.record == RecordRef::Claim(cl2.id)));
        t.commit_purge(OperationContext::new(Actor::Operator), prev2).unwrap();
        assert!(t.inspect_artifact_passage(p2.id).unwrap().unwrap().text.is_none());
        assert!(t.inspect_claim(cl2.id).unwrap().unwrap().proposition.is_none());

        // Snapshot retract + purge invalidates passages & removes blobs/evidence.
        let (_c3, s3) = t.artifact_fixture(vec![3; 64]);
        let p3 = t.pass(s3.id, 0, "snapshot retract lineage").passages.pop().unwrap();
        t.retract(OperationContext::new(Actor::Operator), RecordRef::ArtifactSnapshot(s3.id), 1).unwrap();
        assert_eq!(t.inspect_artifact_passage(p3.id).unwrap().unwrap().availability.state, RecordState::Unsupported);
        let prev3 = t.preview_purge(Actor::Operator, RecordRef::ArtifactSnapshot(s3.id)).unwrap();
        t.commit_purge(OperationContext::new(Actor::Operator), prev3).unwrap();
        assert!(!t.inspect_artifact_snapshot(s3.id).unwrap().unwrap().payload_available);
        assert!(t.materialize_artifact_snapshot(s3.id).unwrap().is_none());
        assert!(t.inspect_evidence(p3.evidence.id).unwrap().unwrap().text.is_none());

        // Concurrent materialize vs purge is linearized at write_lock.
        let t_arc = TestDb::new();
        let (_c4, s4) = t_arc.artifact_fixture(vec![7; 128]);
        let (_parent, db) = t_arc.into_arc();
        let prev4 = db.preview_purge(Actor::Operator, RecordRef::ArtifactSnapshot(s4.id)).unwrap();
        let observed = Arc::new(Barrier::new(2));
        let cont = Arc::new(Barrier::new(2));
        let mat = {
            let (db, observed, cont) = (Arc::clone(&db), Arc::clone(&observed), Arc::clone(&cont));
            thread::spawn(move || {
                db.materialize_artifact_snapshot_with_observer(s4.id, || {
                    observed.wait();
                    cont.wait();
                })
            })
        };
        observed.wait();
        assert!(db.write_lock.try_lock().is_none());
        let purge_started = Arc::new(Barrier::new(2));
        let purger = {
            let (db, ps) = (Arc::clone(&db), Arc::clone(&purge_started));
            thread::spawn(move || {
                ps.wait();
                db.commit_purge(OperationContext::new(Actor::Operator), prev4)
            })
        };
        purge_started.wait();
        cont.wait();
        assert_eq!(mat.join().unwrap().unwrap().unwrap().bytes, vec![7; 128]);
        purger.join().unwrap().unwrap();
        assert!(db.materialize_artifact_snapshot(s4.id).unwrap().is_none());
    }
}
