use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

// ---------------------------------------------------------------------------
// Stable serialized values retained in mmdb metadata.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTier {
    Short,
    Middle,
    Long,
}

impl fmt::Display for MemoryTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => write!(f, "short"),
            Self::Middle => write!(f, "middle"),
            Self::Long => write!(f, "long"),
        }
    }
}

impl FromStr for MemoryTier {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "short" => Ok(Self::Short),
            "middle" => Ok(Self::Middle),
            "long" => Ok(Self::Long),
            other => anyhow::bail!("unknown MemoryTier: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Active,
    Merged,
    Split,
    Conflicted,
    Pruned,
    Superseded,
}

impl fmt::Display for MemoryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => write!(f, "active"),
            Self::Merged => write!(f, "merged"),
            Self::Split => write!(f, "split"),
            Self::Conflicted => write!(f, "conflicted"),
            Self::Pruned => write!(f, "pruned"),
            Self::Superseded => write!(f, "superseded"),
        }
    }
}

impl FromStr for MemoryStatus {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "merged" => Ok(Self::Merged),
            "split" => Ok(Self::Split),
            "conflicted" => Ok(Self::Conflicted),
            "pruned" => Ok(Self::Pruned),
            "superseded" => Ok(Self::Superseded),
            other => anyhow::bail!("unknown MemoryStatus: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    User,
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => write!(f, "user"),
        }
    }
}

impl FromStr for MemoryKind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "user" => Ok(Self::User),
            other => anyhow::bail!("unknown MemoryKind: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvolutionActionType {
    CandidateCreated,
    ForegroundFailed,
    MemoryPromoted,
    MemoryDowngraded,
    MemoryMerged,
    MemorySuperseded,
    MemorySplit,
    MemoryConflicted,
    MemoryPruned,
    DreamStarted,
    DreamFailed,
    DreamCompleted,
    DreamCancelled,
}

impl fmt::Display for EvolutionActionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CandidateCreated => write!(f, "candidate_created"),
            Self::ForegroundFailed => write!(f, "foreground_failed"),
            Self::MemoryPromoted => write!(f, "memory_promoted"),
            Self::MemoryDowngraded => write!(f, "memory_downgraded"),
            Self::MemoryMerged => write!(f, "memory_merged"),
            Self::MemorySuperseded => write!(f, "memory_superseded"),
            Self::MemorySplit => write!(f, "memory_split"),
            Self::MemoryConflicted => write!(f, "memory_conflicted"),
            Self::MemoryPruned => write!(f, "memory_pruned"),
            Self::DreamStarted => write!(f, "dream_started"),
            Self::DreamFailed => write!(f, "dream_failed"),
            Self::DreamCompleted => write!(f, "dream_completed"),
            Self::DreamCancelled => write!(f, "dream_cancelled"),
        }
    }
}

impl FromStr for EvolutionActionType {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "candidate_created" => Ok(Self::CandidateCreated),
            "foreground_failed" => Ok(Self::ForegroundFailed),
            "memory_promoted" => Ok(Self::MemoryPromoted),
            "memory_downgraded" => Ok(Self::MemoryDowngraded),
            "memory_merged" => Ok(Self::MemoryMerged),
            "memory_superseded" => Ok(Self::MemorySuperseded),
            "memory_split" => Ok(Self::MemorySplit),
            "memory_conflicted" => Ok(Self::MemoryConflicted),
            "memory_pruned" => Ok(Self::MemoryPruned),
            "dream_started" => Ok(Self::DreamStarted),
            "dream_failed" => Ok(Self::DreamFailed),
            "dream_completed" => Ok(Self::DreamCompleted),
            "dream_cancelled" => Ok(Self::DreamCancelled),
            other => anyhow::bail!("unknown EvolutionActionType: {other}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamRunStatus {
    Started,
    Completed,
    Failed,
    Cancelled,
}

impl fmt::Display for DreamRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Started => write!(f, "started"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl FromStr for DreamRunStatus {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "started" => Ok(Self::Started),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => anyhow::bail!("unknown DreamRunStatus: {other}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Core structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub memory_id: String,
    pub kind: MemoryKind,
    pub content: String,
    pub summary: Option<String>,
    /// Stable semantic slot supplied by extraction (for example
    /// `user.preferred_name`). Claims in the same non-content slot supersede
    /// older claims instead of accumulating as unrelated facts.
    #[serde(default)]
    pub memory_key: Option<String>,
    /// Canonical-content fingerprint used for deterministic reinforcement.
    /// Older records omit this field and are upgraded lazily on their next
    /// write.
    #[serde(default)]
    pub content_fingerprint: Option<String>,
    /// Raw episode ids already counted as observations of this fact. This
    /// makes writeback retries idempotent without weakening genuine repeated
    /// mentions from later turns.
    #[serde(default)]
    pub evidence_event_ids: Vec<String>,
    /// Legacy duplicate record ids whose counts and provenance have already
    /// been folded into this canonical record.
    #[serde(default)]
    pub merged_memory_ids: Vec<String>,
    pub tier: MemoryTier,
    pub status: MemoryStatus,
    pub source_type: String,
    pub importance_score: f64,
    pub core_identity_score: f64,
    pub mention_count: i64,
    pub reuse_count: i64,
    pub confidence: f64,
    pub stability_score: f64,
    pub contradiction_risk: f64,
    pub first_seen_at_ts: i64,
    pub last_seen_at_ts: i64,
    pub last_used_at_ts: Option<i64>,
    pub origin_event_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionAction {
    pub action_id: String,
    pub action_type: EvolutionActionType,
    pub memory_id: Option<String>,
    pub session_id: Option<String>,
    pub detail_json: String,
    pub created_at_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DreamRun {
    pub dream_run_id: String,
    pub status: DreamRunStatus,
    pub batch_size: i64,
    pub started_at_ts: i64,
    pub completed_at_ts: Option<i64>,
}

pub struct CompleteDreamRunInput {
    pub run_id: String,
    pub status: DreamRunStatus,
    pub completed_at_ts: i64,
    pub batch_size: i64,
}

// ---------------------------------------------------------------------------
// Structs used by other modules (kept stable)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeScores {
    pub importance_score: f64,
    pub core_identity_score: f64,
    pub contradiction_risk: f64,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryCandidate {
    pub content: String,
    pub summary: Option<String>,
    pub kind: MemoryKind,
    pub source_type: String,
    pub source_session_id: Option<String>,
    pub metadata: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionSignals {
    pub mention_strength: f64,
    pub reuse_strength: f64,
    pub correction_pressure: f64,
    pub contradiction_pressure: f64,
    pub staleness: f64,
    pub instability: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvolutionDecision {
    Keep,
    Promote,
    Demote,
    Prune,
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierAction {
    Keep,
    PromoteShortToMiddle,
    PromoteMiddleToLong,
    DemoteLongToMiddle,
    DemoteMiddleToShort,
}

// ---------------------------------------------------------------------------
// Additional types for events, links, usage, audit
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkType {
    MergedInto,
    SupersededBy,
    SplitFrom,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEvent {
    pub event_id: String,
    pub session_id: String,
    pub task_id: Option<String>,
    pub agent_id: Option<String>,
    pub event_type: String,
    pub source_type: String,
    pub content: String,
    pub raw_payload_json: Option<String>,
    pub created_at_ts: i64,
    pub created_at_iso: String,
    pub event_date: String,
    pub importance_hint: Option<f64>,
    pub confidence_hint: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryLink {
    pub link_id: String,
    pub from_memory_id: String,
    pub to_memory_id: String,
    pub link_type: LinkType,
    pub strength: f64,
    pub created_at_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryUsage {
    pub usage_id: String,
    pub memory_id: String,
    pub session_id: String,
    pub task_id: Option<String>,
    pub used_in_turn: i64,
    pub retrieval_reason: String,
    pub outcome: String,
    pub created_at_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryAudit {
    pub audit_id: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub audit_type: String,
    pub memory_id: Option<String>,
    pub detail_json: Option<String>,
    pub created_at_ts: i64,
}
