//! Working-context snapshot contracts (feature B3, v1).
//!
//! A [`WorkingContextSnapshot`] is a compact, self-describing manifest of the
//! agent's current working state: goal, constraints, plan, progress, decisions,
//! blockers, open questions and next actions. It deliberately references
//! artifacts, history turns and memories by identifier rather than embedding
//! their bodies — full history, documents and memory text live behind their
//! own services and are read back through the refs.
//!
//! Boundary rules enforced by this module (and its store in `plugin-context`):
//!
//! * Refs are *readable identifiers*, never copies of prompt/tool payloads.
//! * [`HistoryRef`] / [`MemoryRef`] carry a short `summary` only — never the
//!   full prompt, tool I/O body, credentials or secrets.
//! * `revision` is monotonic; each update bumps it by exactly one.
//! * `watermark` lets a reader detect that underlying data has moved on.
//! * `compact` prunes snapshot revisions only; it never deletes the underlying
//!   history / memory / artifact records those refs point at.

use serde::{Deserialize, Serialize};

/// Schema version for the current snapshot layout. A future incompatible
/// revision must bump this and migrate on read.
pub const WORKING_CONTEXT_SNAPSHOT_VERSION: u32 = 1;

/// A compact, serializable manifest of the current working context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkingContextSnapshot {
    /// Schema version; must equal [`WORKING_CONTEXT_SNAPSHOT_VERSION`].
    pub version: u32,
    /// Monotonic revision of this snapshot. Every update increments by one.
    pub revision: u64,
    /// Data watermark (`"<ms>:<content-hash>"`) used to detect staleness.
    pub watermark: String,
    /// Unix epoch millis when this snapshot was created.
    pub created_at_ms: i64,

    // ---- Core content ------------------------------------------------------
    pub goal: Option<String>,
    pub constraints: Vec<String>,
    pub plan: Vec<PlanStep>,
    pub progress: ProgressSummary,
    pub decisions: Vec<DecisionRecord>,
    pub blockers: Vec<Blocker>,
    pub open_questions: Vec<String>,
    pub next_actions: Vec<ActionItem>,

    // ---- Readable references (bodies live behind their own services) --------
    pub artifact_refs: Vec<ArtifactRef>,
    pub history_refs: Vec<HistoryRef>,
    pub memory_refs: Vec<MemoryRef>,

    // ---- Outstanding external side-effects ---------------------------------
    pub unresolved_effects: Vec<UnresolvedEffect>,
}

/// One row of the working plan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanStep {
    pub id: String,
    pub description: String,
    pub status: StepStatus,
    /// `PlanStep.id` values this step depends on.
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
}

/// Aggregate progress over the plan, derived from the [`PlanStep`] list.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct ProgressSummary {
    pub steps_total: usize,
    pub steps_completed: usize,
    pub steps_in_progress: usize,
    pub steps_blocked: usize,
    /// 0.0..=1.0 fraction of completed steps.
    pub percent_complete: f32,
}

/// A recorded decision with its rationale and alternatives considered.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub id: String,
    pub title: String,
    pub rationale: String,
    pub decided_at_ms: i64,
    pub alternatives: Vec<String>,
    pub chosen: String,
}

/// Something currently blocking progress.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blocker {
    pub id: String,
    pub description: String,
    /// `PlanStep.id` values this blocker holds back.
    pub blocking_step_ids: Vec<String>,
    pub since_ms: i64,
}

/// A concrete next action to take.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionItem {
    pub id: String,
    pub description: String,
    pub priority: ActionPriority,
    pub assigned_to: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionPriority {
    Low,
    Medium,
    High,
    Critical,
}

/// Reference to an external artifact (file, document, image, ...). The body
/// is read back through `uri`; a digest guards against silent drift.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: String,
    /// Free-form kind, e.g. `"file"`, `"document"`, `"image"`.
    pub kind: String,
    /// A URI or path that a service can resolve back into the artifact.
    pub uri: String,
    pub description: Option<String>,
    /// Optional Blake3-style 32-byte content digest (no plaintext embedded).
    pub content_digest: Option<[u8; 32]>,
}

/// Reference to one historical turn. Only a short summary is stored here; the
/// full prompt/response body lives in the history service keyed by `turn_id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryRef {
    pub turn_id: String,
    pub sequence: u64,
    /// Short one-line summary only — never the full prompt/response body.
    pub summary: Option<String>,
    pub timestamp_ms: i64,
}

/// Reference to one memory record. Only a short summary is stored here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryRef {
    pub memory_id: String,
    /// e.g. `"fact"`, `"instruction"`, `"preference"`.
    pub kind: String,
    /// Short summary only — never the full memory body.
    pub summary: Option<String>,
    pub source: Option<String>,
}

/// An external side-effect that has not yet been confirmed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnresolvedEffect {
    pub effect_id: String,
    pub description: String,
    pub status: EffectStatus,
    pub since_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    Unknown,
    Pending,
    Confirmed,
    Failed,
}

/// Maximum byte length we accept for a reference `summary`. This is a hard
/// guardrail so summaries can never silently carry a full prompt or tool body.
pub const REF_SUMMARY_MAX_BYTES: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_constant_is_one() {
        assert_eq!(WORKING_CONTEXT_SNAPSHOT_VERSION, 1);
    }

    #[test]
    fn enums_serialize_into_stable_tokens() {
        let step = StepStatus::InProgress;
        assert_eq!(serde_json::to_string(&step).unwrap(), "\"in_progress\"");
        assert_eq!(
            serde_json::to_string(&EffectStatus::Failed).unwrap(),
            "\"failed\""
        );
        assert_eq!(
            serde_json::to_string(&ActionPriority::Critical).unwrap(),
            "\"critical\""
        );
    }
}
