//! Inert, tokenized inference contracts. Validate model output against the
//! exact evidence, candidate tokens and scope presented to the provider.
use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use mmdb::native_memory::{
    ClaimDomain, EntityKind, EvidenceClass, RecordState, RelationKind, Scope, TemporalFacts,
    TerminalTurnStatus,
};
use serde::{Deserialize, Serialize};

pub const MAX_INFERENCE_EVIDENCE: usize = 64;
pub const MAX_INFERENCE_CANDIDATES: usize = 64;
pub const MAX_DREAM_CHANGES: usize = 128;
pub const MAX_LAWYER_FINDINGS: usize = 64;
pub const MAX_DRAFT_TOKENS: usize = 128;
pub const MAX_ITEM_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_INFERENCE_INPUT_BYTES: usize = 256 * 1024;
pub const MAX_INFERENCE_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_ALIASES: usize = 64;
const MAX_REFERENCES_PER_CHANGE: usize = 64;
const MAX_FINDING_PINS: usize = 64;
pub const SENSITIVE_ITEM_WITHHELD: &str = "[sensitive item withheld]";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceToken(String);

impl EvidenceToken {
    pub fn for_index(index: usize) -> Self {
        Self(format!("e{index}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CandidateToken(String);

impl CandidateToken {
    pub fn for_index(index: usize) -> Self {
        Self(format!("c{index}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DraftToken(String);

impl DraftToken {
    pub fn for_index(index: usize) -> Self {
        Self(format!("d{index}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RelatedEndpointToken(String);

impl RelatedEndpointToken {
    pub fn for_index(index: usize) -> Self {
        Self(format!("x{index}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamTemporalFacts {
    pub observed_at_ms: i64,
    pub source_at_ms: Option<i64>,
    pub valid_from_ms: Option<i64>,
    pub valid_to_ms: Option<i64>,
}

impl From<TemporalFacts> for DreamTemporalFacts {
    fn from(value: TemporalFacts) -> Self {
        Self {
            observed_at_ms: value.observed_at_ms,
            source_at_ms: value.source_at_ms,
            valid_from_ms: value.valid_from_ms,
            valid_to_ms: value.valid_to_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamTerminalStatus {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl From<TerminalTurnStatus> for DreamTerminalStatus {
    fn from(value: TerminalTurnStatus) -> Self {
        match value {
            TerminalTurnStatus::Completed => Self::Completed,
            TerminalTurnStatus::Failed => Self::Failed,
            TerminalTurnStatus::Cancelled => Self::Cancelled,
            TerminalTurnStatus::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamEvidenceLifecycle {
    Direct,
    TerminalTurn { status: DreamTerminalStatus },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamRecordState {
    Active,
    Retracted,
    Superseded,
    Unsupported,
    Purged,
}

impl From<RecordState> for DreamRecordState {
    fn from(value: RecordState) -> Self {
        match value {
            RecordState::Active => Self::Active,
            RecordState::Retracted => Self::Retracted,
            RecordState::Superseded => Self::Superseded,
            RecordState::Unsupported => Self::Unsupported,
            RecordState::Purged => Self::Purged,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamExistingEndpoint {
    Candidate { token: CandidateToken },
    External { token: RelatedEndpointToken },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamCandidateRelation {
    pub from: DreamExistingEndpoint,
    pub to: DreamExistingEndpoint,
    pub kind: DreamRelationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Evidence,
    Claim,
    Entity,
    SemanticRelation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreatedDraftKind {
    Claim,
    Entity,
    Relation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamEvidence {
    pub token: EvidenceToken,
    pub class: EvidenceClass,
    pub temporal: DreamTemporalFacts,
    pub lifecycle: DreamEvidenceLifecycle,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamCandidate {
    pub token: CandidateToken,
    pub kind: CandidateKind,
    pub temporal: DreamTemporalFacts,
    pub state: DreamRecordState,
    pub evidence_class: Option<EvidenceClass>,
    pub lifecycle: Option<DreamEvidenceLifecycle>,
    pub relation: Option<DreamCandidateRelation>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamInput {
    pub scope: Scope,
    pub observed_at_ms: i64,
    pub evidence: Vec<DreamEvidence>,
    pub candidates: Vec<DreamCandidate>,
    pub draft_tokens: Vec<DraftToken>,
}

impl DreamInput {
    pub fn new(
        scope: Scope,
        observed_at_ms: i64,
        evidence: Vec<DreamEvidence>,
        candidates: Vec<DreamCandidate>,
    ) -> anyhow::Result<Self> {
        let input = Self {
            scope,
            observed_at_ms,
            evidence,
            candidates,
            draft_tokens: (0..MAX_DRAFT_TOKENS).map(DraftToken::for_index).collect(),
        };
        input.validate()?;
        Ok(input)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.evidence.is_empty() && self.evidence.len() <= MAX_INFERENCE_EVIDENCE,
            "Dream input requires 1..={MAX_INFERENCE_EVIDENCE} evidence items"
        );
        anyhow::ensure!(
            self.candidates.len() <= MAX_INFERENCE_CANDIDATES,
            "Dream input cannot contain more than {MAX_INFERENCE_CANDIDATES} candidates"
        );
        anyhow::ensure!(
            self.draft_tokens.len() == MAX_DRAFT_TOKENS,
            "Dream input must carry the fixed draft-token pool"
        );
        ensure_unique(self.evidence.iter().map(|item| &item.token), "evidence")?;
        ensure_unique(self.candidates.iter().map(|item| &item.token), "candidate")?;
        ensure_unique(self.draft_tokens.iter(), "draft")?;
        for item in &self.evidence {
            validate_bounded_text(&item.text, "Dream evidence text")?;
        }
        for item in &self.candidates {
            validate_bounded_text(&item.text, "Dream candidate text")?;
            anyhow::ensure!(
                matches!(item.kind, CandidateKind::SemanticRelation) == item.relation.is_some(),
                "Dream relation candidate metadata must match its candidate kind"
            );
            anyhow::ensure!(
                matches!(item.kind, CandidateKind::Evidence)
                    == (item.evidence_class.is_some() && item.lifecycle.is_some()),
                "Dream evidence candidate metadata must match its candidate kind"
            );
            if !matches!(item.kind, CandidateKind::Evidence) {
                anyhow::ensure!(
                    item.evidence_class.is_none() && item.lifecycle.is_none(),
                    "non-evidence candidates cannot carry evidence metadata"
                );
            }
            if let Some(relation) = &item.relation {
                for endpoint in [&relation.from, &relation.to] {
                    if let DreamExistingEndpoint::Candidate { token } = endpoint {
                        anyhow::ensure!(
                            self.candidates
                                .iter()
                                .any(|candidate| &candidate.token == token),
                            "Dream relation metadata referenced an unknown candidate token"
                        );
                    }
                }
            }
        }
        ensure_encoded_bound(self, MAX_INFERENCE_INPUT_BYTES, "Dream input")
    }

    fn evidence_tokens(&self) -> BTreeSet<&EvidenceToken> {
        self.evidence.iter().map(|item| &item.token).collect()
    }

    fn candidate_kinds(&self) -> BTreeMap<&CandidateToken, CandidateKind> {
        self.candidates
            .iter()
            .map(|item| (&item.token, item.kind))
            .collect()
    }

    fn draft_tokens(&self) -> BTreeSet<&DraftToken> {
        self.draft_tokens.iter().collect()
    }

    pub fn provider_safe_projection(&self) -> Self {
        let mut projected = self.clone();
        for item in &mut projected.evidence {
            item.text = provider_safe_text(&item.text);
        }
        for item in &mut projected.candidates {
            item.text = provider_safe_text(&item.text);
        }
        projected
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamClaimDomain {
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

impl From<DreamClaimDomain> for ClaimDomain {
    fn from(value: DreamClaimDomain) -> Self {
        match value {
            DreamClaimDomain::UserProfile => Self::UserProfile,
            DreamClaimDomain::UserPreference => Self::UserPreference,
            DreamClaimDomain::UserNote => Self::UserNote,
            DreamClaimDomain::ExternalFact => Self::ExternalFact,
            DreamClaimDomain::WorkspaceFact => Self::WorkspaceFact,
            DreamClaimDomain::SessionContext => Self::SessionContext,
            DreamClaimDomain::ArtifactContent => Self::ArtifactContent,
            DreamClaimDomain::SystemFact => Self::SystemFact,
            DreamClaimDomain::AssistantCommitment => Self::AssistantCommitment,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamEntityKind {
    Person,
    Organization,
    Place,
    Work,
    Concept,
    Artifact,
    Event,
    Other,
}

impl From<DreamEntityKind> for EntityKind {
    fn from(value: DreamEntityKind) -> Self {
        match value {
            DreamEntityKind::Person => Self::Person,
            DreamEntityKind::Organization => Self::Organization,
            DreamEntityKind::Place => Self::Place,
            DreamEntityKind::Work => Self::Work,
            DreamEntityKind::Concept => Self::Concept,
            DreamEntityKind::Artifact => Self::Artifact,
            DreamEntityKind::Event => Self::Event,
            DreamEntityKind::Other => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamRelationKind {
    Supports,
    Contradicts,
    Supersedes,
    About,
    RefersTo,
    DerivedFrom,
    CanonicalizesTo,
}

impl From<DreamRelationKind> for RelationKind {
    fn from(value: DreamRelationKind) -> Self {
        match value {
            DreamRelationKind::Supports => Self::Supports,
            DreamRelationKind::Contradicts => Self::Contradicts,
            DreamRelationKind::Supersedes => Self::Supersedes,
            DreamRelationKind::About => Self::About,
            DreamRelationKind::RefersTo => Self::RefersTo,
            DreamRelationKind::DerivedFrom => Self::DerivedFrom,
            DreamRelationKind::CanonicalizesTo => Self::CanonicalizesTo,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamEndpoint {
    Draft { token: DraftToken },
    Candidate { token: CandidateToken },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DreamChange {
    CreateClaim {
        draft: DraftToken,
        domain: DreamClaimDomain,
        proposition: String,
        evidence: Vec<EvidenceToken>,
    },
    CreateEntity {
        draft: DraftToken,
        kind: DreamEntityKind,
        canonical_name: String,
        aliases: Vec<String>,
        evidence: Vec<EvidenceToken>,
    },
    CreateRelation {
        draft: DraftToken,
        from: DreamEndpoint,
        to: DreamEndpoint,
        kind: DreamRelationKind,
        evidence: Vec<EvidenceToken>,
        qualifier: Option<String>,
    },
    Retract {
        target: CandidateToken,
    },
    Supersede {
        target: CandidateToken,
        replacement: DraftToken,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DreamOutput {
    pub changes: Vec<DreamChange>,
}

impl DreamOutput {
    pub fn validate_for(&self, input: &DreamInput) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.changes.len() <= MAX_DREAM_CHANGES,
            "Dream output cannot contain more than {MAX_DREAM_CHANGES} changes"
        );
        ensure_encoded_bound(self, MAX_INFERENCE_OUTPUT_BYTES, "Dream output")?;

        let evidence_tokens = input.evidence_tokens();
        let candidate_kinds = input.candidate_kinds();
        let allowed_drafts = input.draft_tokens();
        let mut created_drafts = BTreeMap::new();
        for change in &self.changes {
            let created = match change {
                DreamChange::CreateClaim {
                    draft,
                    proposition,
                    evidence,
                    ..
                } => {
                    validate_bounded_text(proposition, "Dream claim proposition")?;
                    validate_evidence_tokens(evidence, &evidence_tokens)?;
                    Some((draft, CreatedDraftKind::Claim))
                }
                DreamChange::CreateEntity {
                    draft,
                    canonical_name,
                    aliases,
                    evidence,
                    ..
                } => {
                    validate_bounded_text(canonical_name, "Dream entity name")?;
                    anyhow::ensure!(
                        aliases.len() <= MAX_ALIASES,
                        "Dream entity cannot contain more than {MAX_ALIASES} aliases"
                    );
                    for alias in aliases {
                        validate_bounded_text(alias, "Dream entity alias")?;
                    }
                    validate_evidence_tokens(evidence, &evidence_tokens)?;
                    Some((draft, CreatedDraftKind::Entity))
                }
                DreamChange::CreateRelation {
                    draft,
                    from,
                    to,
                    evidence,
                    qualifier,
                    ..
                } => {
                    anyhow::ensure!(from != to, "Dream relation endpoints must differ");
                    validate_endpoint(from, &allowed_drafts, &candidate_kinds)?;
                    validate_endpoint(to, &allowed_drafts, &candidate_kinds)?;
                    validate_evidence_tokens(evidence, &evidence_tokens)?;
                    if let Some(qualifier) = qualifier {
                        validate_bounded_text(qualifier, "Dream relation qualifier")?;
                    }
                    Some((draft, CreatedDraftKind::Relation))
                }
                DreamChange::Retract { target } => {
                    anyhow::ensure!(
                        candidate_kinds.contains_key(target),
                        "Dream output referenced an unknown candidate token"
                    );
                    None
                }
                DreamChange::Supersede {
                    target,
                    replacement,
                } => {
                    anyhow::ensure!(
                        candidate_kinds.contains_key(target),
                        "Dream output referenced an unknown candidate token"
                    );
                    anyhow::ensure!(
                        allowed_drafts.contains(replacement),
                        "Dream output referenced an unknown draft token"
                    );
                    None
                }
            };
            if let Some((draft, kind)) = created {
                anyhow::ensure!(
                    allowed_drafts.contains(draft),
                    "Dream output referenced an unknown draft token"
                );
                anyhow::ensure!(
                    created_drafts.insert(draft, kind).is_none(),
                    "Dream output reused a draft token"
                );
            }
        }

        for change in &self.changes {
            match change {
                DreamChange::CreateRelation { from, to, .. } => {
                    for endpoint in [from, to] {
                        if let DreamEndpoint::Draft { token } = endpoint {
                            anyhow::ensure!(
                                matches!(
                                    created_drafts.get(token),
                                    Some(CreatedDraftKind::Claim | CreatedDraftKind::Entity)
                                ),
                                "Dream relation draft endpoint is not a claim or entity"
                            );
                        }
                    }
                }
                DreamChange::Supersede {
                    target,
                    replacement,
                } => {
                    let compatible = matches!(
                        (created_drafts.get(replacement), candidate_kinds.get(target)),
                        (Some(CreatedDraftKind::Claim), Some(CandidateKind::Claim))
                            | (Some(CreatedDraftKind::Entity), Some(CandidateKind::Entity))
                    );
                    anyhow::ensure!(
                        compatible,
                        "Dream supersession must replace a claim or entity with the same kind"
                    );
                }
                DreamChange::CreateClaim { .. }
                | DreamChange::CreateEntity { .. }
                | DreamChange::Retract { .. } => {}
            }
        }
        Ok(())
    }

    /// A second, model-independent boundary before a proposal can become a
    /// native payload. This protects callers that provide a custom
    /// `MemoryInference` implementation instead of `LlmMemoryInference`.
    pub fn validate_provider_safe(&self) -> anyhow::Result<()> {
        for change in &self.changes {
            match change {
                DreamChange::CreateClaim { proposition, .. } => {
                    ensure_provider_safe_text(proposition, "Dream claim proposition")?;
                }
                DreamChange::CreateEntity {
                    canonical_name,
                    aliases,
                    ..
                } => {
                    ensure_provider_safe_text(canonical_name, "Dream entity name")?;
                    for alias in aliases {
                        ensure_provider_safe_text(alias, "Dream entity alias")?;
                    }
                }
                DreamChange::CreateRelation { qualifier, .. } => {
                    if let Some(qualifier) = qualifier {
                        ensure_provider_safe_text(qualifier, "Dream relation qualifier")?;
                    }
                }
                DreamChange::Retract { .. } | DreamChange::Supersede { .. } => {}
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LawyerInput {
    pub dream: DreamInput,
    pub proposal: DreamOutput,
}

impl LawyerInput {
    pub fn new(dream: DreamInput, proposal: DreamOutput) -> anyhow::Result<Self> {
        dream.validate()?;
        proposal.validate_for(&dream)?;
        let input = Self { dream, proposal };
        ensure_encoded_bound(&input, MAX_INFERENCE_INPUT_BYTES, "Lawyer input")?;
        Ok(input)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LawyerVerdict {
    Approve,
    Reject,
    NeedsUser,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LawyerFindingCode {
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
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum LawyerPin {
    Evidence { token: EvidenceToken },
    Candidate { token: CandidateToken },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LawyerFinding {
    pub code: LawyerFindingCode,
    pub change_index: Option<u32>,
    pub pins: Vec<LawyerPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LawyerOutput {
    pub verdict: LawyerVerdict,
    pub findings: Vec<LawyerFinding>,
}

impl LawyerOutput {
    pub fn validate_for(&self, input: &LawyerInput) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.findings.len() <= MAX_LAWYER_FINDINGS,
            "Lawyer output cannot contain more than {MAX_LAWYER_FINDINGS} findings"
        );
        ensure_encoded_bound(self, MAX_INFERENCE_OUTPUT_BYTES, "Lawyer output")?;
        let evidence_tokens = input.dream.evidence_tokens();
        let candidate_kinds = input.dream.candidate_kinds();
        if self.verdict == LawyerVerdict::Approve {
            anyhow::ensure!(
                self.findings.iter().all(|finding| {
                    !matches!(
                        finding.code,
                        LawyerFindingCode::EvidenceInsufficient
                            | LawyerFindingCode::EvidenceContradiction
                            | LawyerFindingCode::ScopeMismatch
                            | LawyerFindingCode::TemporalConflict
                            | LawyerFindingCode::UnsafeMutation
                            | LawyerFindingCode::AmbiguousIdentity
                            | LawyerFindingCode::UnsupportedChange
                    )
                }),
                "Lawyer approve verdict contradicts a blocking finding"
            );
        } else {
            anyhow::ensure!(
                !self.findings.is_empty(),
                "a non-approve Lawyer verdict requires a structured finding"
            );
        }
        for finding in &self.findings {
            if let Some(index) = finding.change_index {
                anyhow::ensure!(
                    (index as usize) < input.proposal.changes.len(),
                    "Lawyer finding references an unknown change index"
                );
            }
            anyhow::ensure!(
                finding.pins.len() <= MAX_FINDING_PINS,
                "Lawyer finding cannot contain more than {MAX_FINDING_PINS} pins"
            );
            for pin in &finding.pins {
                match pin {
                    LawyerPin::Evidence { token } => anyhow::ensure!(
                        evidence_tokens.contains(token),
                        "Lawyer output referenced an unknown evidence token"
                    ),
                    LawyerPin::Candidate { token } => anyhow::ensure!(
                        candidate_kinds.contains_key(token),
                        "Lawyer output referenced an unknown candidate token"
                    ),
                }
            }
        }
        Ok(())
    }
}

#[async_trait]
pub trait MemoryInference: Send + Sync {
    async fn dream(&self, input: &DreamInput) -> anyhow::Result<DreamOutput>;
    async fn lawyer(&self, input: &LawyerInput) -> anyhow::Result<LawyerOutput>;
}

pub fn text_looks_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const STRUCTURED_MARKERS: [&str; 36] = [
        "_secret_",
        "_private_",
        "_sensitive_",
        "do_not_leak",
        "dont_leak",
        "password=",
        "password:",
        "password is ",
        "passphrase=",
        "passphrase:",
        "seed phrase",
        "pin=",
        "pin:",
        "otp=",
        "otp:",
        "api_key",
        "api-key",
        "apikey",
        "api key",
        "client_secret",
        "access_token",
        "refresh_token",
        "session_token",
        "token=",
        "token:",
        "authorization:",
        "authorization=",
        "bearer ",
        "private key",
        "private_key",
        "secret key",
        "credential:",
        "credential=",
        "secret:",
        "secret=",
        "secret is ",
    ];
    if STRUCTURED_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || lower.contains("-----begin ")
    {
        return true;
    }

    text.split(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    })
    .any(secret_shaped_token)
}

fn secret_shaped_token(token: &str) -> bool {
    let token = token.trim_matches(|character: char| matches!(character, ':' | '=' | '.'));
    let lower = token.to_ascii_lowercase();
    if (lower.starts_with("sk-") && token.len() >= 12)
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("glpat-")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("npm_")
        || lower.starts_with("pypi-")
        || lower.starts_with("hf_")
        || token.starts_with("AIza")
        || (token.starts_with("AKIA") && token.len() >= 16)
    {
        return true;
    }
    token.len() >= 24
        && token.starts_with("eyJ")
        && token.bytes().filter(|byte| *byte == b'.').count() >= 2
}

pub fn label_looks_sensitive(label: &str) -> bool {
    let unescaped = label.replace("~1", "/").replace("~0", "~");
    let normalized = unescaped
        .to_ascii_lowercase()
        .replace(['/', '~', '_', '-'], "");
    [
        "secret",
        "password",
        "token",
        "authorization",
        "credential",
        "apikey",
        "private",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
}

pub fn provider_safe_text(text: &str) -> String {
    if text_looks_sensitive(text) {
        SENSITIVE_ITEM_WITHHELD.to_string()
    } else {
        text.to_string()
    }
}

fn ensure_provider_safe_text(text: &str, label: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !text_looks_sensitive(text),
        "{label} contains sensitive-looking content"
    );
    Ok(())
}

fn validate_endpoint(
    endpoint: &DreamEndpoint,
    drafts: &BTreeSet<&DraftToken>,
    candidates: &BTreeMap<&CandidateToken, CandidateKind>,
) -> anyhow::Result<()> {
    match endpoint {
        DreamEndpoint::Draft { token } => anyhow::ensure!(
            drafts.contains(token),
            "Dream output referenced an unknown draft token"
        ),
        DreamEndpoint::Candidate { token } => {
            let kind = candidates.get(token).ok_or_else(|| {
                anyhow::anyhow!("Dream output referenced an unknown candidate token")
            })?;
            anyhow::ensure!(
                !matches!(kind, CandidateKind::SemanticRelation),
                "Dream relation endpoint cannot be a semantic relation"
            );
        }
    }
    Ok(())
}

fn validate_evidence_tokens(
    tokens: &[EvidenceToken],
    allowed: &BTreeSet<&EvidenceToken>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !tokens.is_empty() && tokens.len() <= MAX_REFERENCES_PER_CHANGE,
        "Dream change requires 1..={MAX_REFERENCES_PER_CHANGE} evidence tokens"
    );
    ensure_unique(tokens.iter(), "Dream evidence reference")?;
    anyhow::ensure!(
        tokens.iter().all(|token| allowed.contains(token)),
        "Dream output referenced an unknown evidence token"
    );
    Ok(())
}

fn ensure_unique<'a, T: Ord + 'a>(
    values: impl IntoIterator<Item = &'a T>,
    label: &str,
) -> anyhow::Result<()> {
    let values = values.into_iter().collect::<Vec<_>>();
    let unique = values.iter().copied().collect::<BTreeSet<_>>();
    anyhow::ensure!(
        values.len() == unique.len(),
        "{label} tokens must be unique"
    );
    Ok(())
}

fn validate_bounded_text(text: &str, label: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "{label} must not be empty");
    anyhow::ensure!(
        text.len() <= MAX_ITEM_TEXT_BYTES,
        "{label} exceeds {MAX_ITEM_TEXT_BYTES} bytes"
    );
    Ok(())
}

fn ensure_encoded_bound<T: Serialize>(
    value: &T,
    max_bytes: usize,
    label: &str,
) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    anyhow::ensure!(
        bytes.len() <= max_bytes,
        "{label} exceeds {max_bytes} bytes"
    );
    Ok(())
}
