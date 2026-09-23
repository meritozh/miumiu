//! Run lifecycle persistence records and the storage lease the run engine
//! needs.
//!
//! The records are plain persistence DTOs. The `RunStoreLease` trait exposes
//! exactly the typed operations the run engine performs, so `plugin-runs` can
//! hold `Arc<dyn RunStoreLease>` without depending on the concrete
//! `RuntimeStore` (which lives in `plugin-store` / the root crate). The
//! namespace constants and key formats live in the `RuntimeStore`
//! implementation of this trait, preserving the on-disk layout exactly.

use async_trait::async_trait;
use miumiu_contracts::llm::{CacheStatus, ModelUsage, UsageSource};
use miumiu_contracts::prompts::SegmentDigestView;
use miumiu_core::{RunKind, RunPhase};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    pub fn legacy_status(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub kind: RunKind,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    pub status: RunStatus,
    pub phase: RunPhase,
    pub attempt: u32,
    pub current_step_id: Option<u64>,
    pub started_at_ts: u64,
    pub updated_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub step_id: u64,
    pub phase: RunPhase,
    pub status: StepStatus,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProgressRecord {
    pub schema_version: u32,
    pub run_id: String,
    pub epoch: u64,
    pub model_iterations: u64,
    pub compacted_messages: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub updated_at_ts: u64,
}

/// Terminal state of one model dispatch, recorded even when the stream fails
/// or is cancelled mid-flight so the side-channel has a record of every attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IterationStatus {
    /// Stream completed and usage was observed.
    Success,
    /// The request failed (transport/decode error, deadline, budget, stall).
    Error,
    /// The caller aborted mid-flight.
    Cancelled,
}

/// Whether the production request prefix stayed stable versus the previous
/// production dispatch. The first sample has no prior request to compare
/// against and must be reported as `Unavailable`, never as `Stable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum PrefixStability {
    Stable,
    Changed,
    /// No comparison possible (first sample, or no candidate). The default so
    /// historical / absent fields never deserialize as a fabricated Stable.
    #[default]
    Unavailable,
}

/// Metadata-only record of one shadow-planner iteration (B4 side-channel).
///
/// Persisted alongside the run so shadow manifests can be replayed and diffed
/// offline. It stores ONLY metadata: segment digests, token estimates, enum
/// values, and the working-context revision/watermark. It deliberately never
/// stores prompt bodies, tool results, `Authorization` material, or
/// `provider_raw` (which may embed provider wire detail).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShadowIterationRecord {
    pub run_id: String,
    /// Monotonic, run-wide unique dispatch ordinal (never reset per epoch).
    pub iteration: u32,
    /// Digest-only view of the *real* production request segments
    /// (system / history by role / tool definitions) at this boundary.
    pub segment_digests: Vec<SegmentDigestView>,
    pub token_estimate_production: u64,
    /// Deterministic candidate projection token estimate. `None` when the
    /// shadow planner is disabled or no working-context snapshot was available
    /// — a candidate absence is NEVER represented as `Some(0)`, so a zero
    /// sample can never be mistaken for a real (empty) candidate cost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_estimate_shadow: Option<u64>,
    /// `candidate - production` token delta. `None` exactly when there is no
    /// candidate (shadow off / no snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_delta: Option<i64>,
    pub token_source: UsageSource,
    /// Production stable-prefix digest (system + tool definitions only; the
    /// dynamic history tail never moves it).
    pub stable_prefix_digest: [u8; 32],
    /// Consecutive-production prefix stability: this dispatch's production
    /// stable prefix versus the PREVIOUS production dispatch. The first sample
    /// has no prior request and is [`PrefixStability::Unavailable`].
    pub prefix_stable: PrefixStability,
    /// Candidate-vs-production prefix stability: the candidate projection's
    /// stable prefix versus this production dispatch's stable prefix.
    /// `Unavailable` when there is no candidate (shadow off / no snapshot).
    #[serde(default)]
    pub candidate_prefix: PrefixStability,
    /// Per-iteration delta: messages compacted since the previous dispatch.
    pub compact_delta: i64,
    pub wc_revision: u64,
    pub wc_watermark: String,
    pub memory_query_digest: Option<[u8; 32]>,
    pub memory_content_digest: Option<[u8; 32]>,
    /// Per-dispatch cache status (NOT a cumulative run summary).
    pub cache_status: CacheStatus,
    pub recorded_at_ms: i64,
    /// Rich usage for exactly this dispatch. `None` when the stream failed
    /// before any usage was observed.
    pub model_usage: Option<ModelUsage>,
    /// Time from `request.stream()` to the first non-empty text delta.
    pub ttft_ms: Option<u64>,
    /// Total wall-clock latency of this dispatch (request prepare -> stream end).
    pub total_latency_ms: Option<u64>,
    /// Terminal state of this dispatch, recorded even on failure/cancellation.
    pub status: IterationStatus,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub runs: usize,
    pub steps: usize,
    pub chat_turns: usize,
    pub conversation_turns: usize,
}

/// Storage operations the run engine performs against the durable store.
///
/// Implemented by `RuntimeStore` (root crate today; `plugin-store` later).
/// The run engine depends only on this object-safe trait.
#[async_trait]
pub trait RunStoreLease: Send + Sync {
    /// Persist (or overwrite) a run record.
    fn put_run(&self, record: &RunRecord) -> anyhow::Result<()>;
    /// Read a single run record by id.
    fn get_run(&self, run_id: &str) -> anyhow::Result<Option<RunRecord>>;
    /// Scan all run records.
    fn scan_runs(&self) -> anyhow::Result<Vec<RunRecord>>;
    /// Persist a single step record (keyed by run + step id).
    fn put_step(&self, step: &StepRecord) -> anyhow::Result<()>;
    /// Scan all step records.
    fn scan_steps(&self) -> anyhow::Result<Vec<StepRecord>>;
    /// Scan step records whose keys start with `prefix` (a run id).
    fn scan_steps_prefixed(&self, prefix: &str) -> anyhow::Result<Vec<StepRecord>>;
    /// Persist latest agent-loop progress for a run.
    fn put_agent_progress(&self, record: &AgentProgressRecord) -> anyhow::Result<()>;
    /// Read latest agent-loop progress for a run.
    fn get_agent_progress(&self, run_id: &str) -> anyhow::Result<Option<AgentProgressRecord>>;

    async fn start_chat_turn(&self, session_id: &str, turn_id: &str) -> anyhow::Result<()>;
    async fn finish_chat_turn(
        &self,
        turn_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()>;
    async fn interrupt_running_chat_turns(&self, error: &str) -> anyhow::Result<usize>;
    async fn interrupt_running_conversation_turns(&self, error: &str) -> anyhow::Result<usize>;

    /// Persist one shadow-planner iteration metadata record. Default impl
    /// rejects the call so stores that predate this seam keep compiling; a
    /// real store overrides both methods.
    fn put_shadow_iteration(&self, _record: &ShadowIterationRecord) -> anyhow::Result<()> {
        Err(anyhow::anyhow!(
            "shadow iterations not implemented by this store"
        ))
    }

    /// Scan shadow-planner iteration records for a run, in insertion order.
    fn scan_shadow_iterations(&self, _run_id: &str) -> anyhow::Result<Vec<ShadowIterationRecord>> {
        Err(anyhow::anyhow!(
            "shadow iterations not implemented by this store"
        ))
    }
}
