//! Persistent working-context store (feature B3, v2).
//!
//! [`WorkingContextStore`] owns the current [`WorkingContextSnapshot`] and a
//! revision history backed by [`WorkingContextStoreLease`]. It enforces:
//!
//! * `revision` increments by exactly one on every successful [`update`].
//! * `watermark` mixes the clock and a content fingerprint, so editing the
//!   content (at a fixed clock) changes the watermark.
//! * CAS (compare-and-swap) on every [`update`]: concurrent writers conflict
//!   instead of silently overwriting each other.
//! * [`compact`] drops old *snapshot revisions* only. It never reaches into
//!   the history/memory/artifact services — see [`HistoryBacking`].
//! * Reference `summary` fields are clamped to
//!   [`REF_SUMMARY_MAX_BYTES`] so a ref can never smuggle a full prompt or
//!   tool payload.
//! * Persisted snapshots carry a `schema_version` wrapper; unknown or corrupt
//!   data fails loudly rather than panicking or silently discarding.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use miumiu_contracts::working_context::{
    ActionItem, ArtifactRef, Blocker, DecisionRecord, EffectStatus, HistoryRef, MemoryRef,
    PlanStep, ProgressSummary, StepStatus, UnresolvedEffect, WORKING_CONTEXT_SNAPSHOT_VERSION,
};
use miumiu_contracts::WorkingContextSnapshot;
use miumiu_storage_contracts::working_context::{
    InMemoryWorkingContextLease, WorkingContextStoreLease,
};

/// Schema version for the persisted snapshot wrapper format. Bump when the
/// on-disk serialization layout of [`PersistedSnapshot`] changes.
pub const PERSISTED_SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Optional patch applied onto the current snapshot to produce the next
/// revision. `None` leaves the field untouched; `Some(None)` clears it.
#[derive(Debug, Default, Clone)]
pub struct SnapshotPatch {
    pub goal: Option<Option<String>>,
    pub constraints: Option<Vec<String>>,
    pub plan: Option<Vec<PlanStep>>,
    pub decisions: Option<Vec<DecisionRecord>>,
    pub blockers: Option<Vec<Blocker>>,
    pub open_questions: Option<Vec<String>>,
    pub next_actions: Option<Vec<ActionItem>>,
    pub artifact_refs: Option<Vec<ArtifactRef>>,
    pub history_refs: Option<Vec<HistoryRef>>,
    pub memory_refs: Option<Vec<MemoryRef>>,
    pub unresolved_effects: Option<Vec<UnresolvedEffect>>,
}

/// A test/observation seam over the underlying history service. The store only
/// ever *registers* readable turn ids here; [`WorkingContextStore::compact`]
/// is contractually forbidden from asking for deletions, so a well-behaved
/// implementation's `delete_turn` list must stay empty after `compact`.
#[derive(Default, Clone)]
pub struct HistoryBacking {
    inner: Arc<Mutex<BackingInner>>,
}

#[derive(Default)]
struct BackingInner {
    live_turns: Vec<String>,
    deleted_turns: Vec<String>,
}

impl HistoryBacking {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that a turn now exists and is readable by `turn_id`.
    pub fn register_turn(&self, turn_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.live_turns.iter().any(|t| t == turn_id) {
            inner.live_turns.push(turn_id.to_string());
        }
    }

    /// Delete a turn from the underlying history. The working-context store
    /// itself never calls this; the seam exists so tests can prove `compact`
    /// does not call it.
    pub fn delete_turn(&self, turn_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.live_turns.retain(|t| t != turn_id);
        inner.deleted_turns.push(turn_id.to_string());
    }

    pub fn turn_exists(&self, turn_id: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .live_turns
            .iter()
            .any(|t| t == turn_id)
    }

    pub fn deleted_turns(&self) -> Vec<String> {
        self.inner.lock().unwrap().deleted_turns.clone()
    }
}

/// Outer wrapper persisted to storage. Separates the wire format version from
/// the snapshot's own `version` field.
#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedSnapshot {
    schema_version: u32,
    snapshot: WorkingContextSnapshot,
}

/// Persistent, monotonically-revising working-context store.
///
/// The store is **multi-run**: it serves many `run_id`s from one lease. Each
/// run has its own revision counter and cache, isolated on disk by the lease's
/// per-run directory. An active run's working context is never shared with
/// another run; cross-session memory refs are just pointers, not mutable state.
pub struct WorkingContextStore {
    lease: Arc<dyn WorkingContextStoreLease>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Per-run cached current snapshots.
    cache: Mutex<HashMap<String, WorkingContextSnapshot>>,
    backing: HistoryBacking,
}

impl Default for WorkingContextStore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkingContextStore {
    /// Create an in-memory store with a real wall clock and a fresh lease.
    /// Suitable for tests and single-process prototypes.
    pub fn new() -> Self {
        Self::with_clock(|| chrono::Utc::now().timestamp_millis())
    }

    /// Create an in-memory store with an injectable clock (used by tests for
    /// deterministic watermarks).
    pub fn with_clock(now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        let lease = Arc::new(InMemoryWorkingContextLease::new());
        Self::persistent(lease, now).expect("in-memory store always succeeds")
    }

    /// Create a multi-run persistent store backed by the given lease.
    ///
    /// No empty revision-0 snapshot is eagerly written: a run starts as
    /// ephemeral "no snapshot yet" and is first persisted by `update`. This
    /// avoids fabricating empty state on disk.
    pub fn persistent(
        lease: Arc<dyn WorkingContextStoreLease>,
        clock: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let clock = Arc::new(clock);
        Ok(Self {
            lease,
            clock,
            cache: Mutex::new(HashMap::new()),
            backing: HistoryBacking::new(),
        })
    }

    /// Attach an externally-owned history backing (e.g. one recording deletions).
    pub fn with_history_backing(mut self, backing: HistoryBacking) -> Self {
        self.backing = backing;
        self
    }

    pub fn history_backing(&self) -> &HistoryBacking {
        &self.backing
    }

    /// Load the current snapshot for `run_id` from the lease (or cache).
    ///
    /// * No persisted revision → `Ok(None)` (first run; nothing on disk yet).
    /// * A latest revision exists but its bytes are missing → `Err(...)`
    ///   (inconsistent storage state, never silently treated as empty).
    /// * Corrupt bytes / unknown schema version → `Err(...)`.
    /// No revision-0 snapshot is ever fabricated by this read.
    fn load_current_locked(
        &self,
        cache: &mut HashMap<String, WorkingContextSnapshot>,
        run_id: &str,
    ) -> anyhow::Result<Option<WorkingContextSnapshot>> {
        if let Some(snap) = cache.get(run_id) {
            return Ok(Some(snap.clone()));
        }
        let loaded = match self.lease.latest_revision(run_id)? {
            Some(rev) => match self.lease.get_snapshot(run_id, rev)? {
                Some(bytes) => Some(deserialize_snapshot(&bytes)?),
                None => {
                    anyhow::bail!(
                        "working-context lease is inconsistent: latest_revision({run_id}) = {rev}                          but no snapshot bytes were returned"
                    );
                }
            },
            None => None,
        };
        if let Some(snap) = &loaded {
            cache.insert(run_id.to_string(), snap.clone());
        }
        Ok(loaded)
    }

    /// Current snapshot for `run_id`.
    ///
    /// * No persisted snapshot (first run, no latest revision) → `Ok(None)`.
    /// * Corrupt bytes, unknown schema version, or a lease I/O error → `Err(...)`.
    ///   Corruption is never silently downgraded to "empty".
    pub fn snapshot(&self, run_id: &str) -> anyhow::Result<Option<WorkingContextSnapshot>> {
        let mut cache = self.cache.lock().unwrap();
        self.load_current_locked(&mut cache, run_id)
    }

    /// Atomic update for `run_id`: apply `patch`, bump `revision` by one,
    /// recompute progress and watermark, and persist via CAS.
    pub fn update(
        &self,
        run_id: &str,
        patch: SnapshotPatch,
    ) -> anyhow::Result<WorkingContextSnapshot> {
        let mut cache = self.cache.lock().unwrap();
        // A run that has never been written starts from a throwaway revision-0
        // snapshot. Its clock value is irrelevant (the new snapshot below
        // re-stamps `created_at_ms`); pass 0 so a fresh run does not consume an
        // extra clock tick.
        let prev = self
            .load_current_locked(&mut cache, run_id)?
            .unwrap_or_else(|| empty_snapshot(0));
        let mut next = prev.clone();

        if let Some(goal) = patch.goal {
            next.goal = goal;
        }
        if let Some(constraints) = patch.constraints {
            next.constraints = constraints;
        }
        if let Some(plan) = patch.plan {
            next.plan = plan;
        }
        next.progress = summarize_progress(&next.plan);
        if let Some(decisions) = patch.decisions {
            next.decisions = decisions;
        }
        if let Some(blockers) = patch.blockers {
            next.blockers = blockers;
        }
        if let Some(open_questions) = patch.open_questions {
            next.open_questions = open_questions;
        }
        if let Some(next_actions) = patch.next_actions {
            next.next_actions = next_actions;
        }
        if let Some(artifact_refs) = patch.artifact_refs {
            next.artifact_refs = artifact_refs;
        }
        if let Some(history_refs) = patch.history_refs {
            next.history_refs = history_refs;
        }
        if let Some(memory_refs) = patch.memory_refs {
            next.memory_refs = memory_refs;
        }
        if let Some(unresolved_effects) = patch.unresolved_effects {
            next.unresolved_effects = unresolved_effects;
        }

        // Sanitize: reference summaries must stay short (no prompt bodies).
        for h in &mut next.history_refs {
            h.summary = clamp_summary(h.summary.take());
        }
        for m in &mut next.memory_refs {
            m.summary = clamp_summary(m.summary.take());
        }

        next.revision = prev.revision + 1;
        next.created_at_ms = (self.clock)();
        next.watermark = watermark(next.created_at_ms, &content_of(&next));

        let persisted = PersistedSnapshot {
            schema_version: PERSISTED_SNAPSHOT_SCHEMA_VERSION,
            snapshot: next.clone(),
        };
        let bytes = serde_json::to_vec(&persisted)?;

        let expected_revision = prev.revision;
        let new_revision = next.revision;
        let cas_ok =
            self.lease
                .cas_put_snapshot(run_id, expected_revision, new_revision, &bytes)?;
        if !cas_ok {
            anyhow::bail!(
                "CAS conflict: expected revision {expected_revision},                  but the store has moved on. Concurrent update detected."
            );
        }

        for h in &next.history_refs {
            self.backing.register_turn(&h.turn_id);
        }

        cache.insert(run_id.to_string(), next.clone());
        Ok(next)
    }

    /// Prune old snapshot revisions for `run_id`, keeping at most
    /// `keep_revisions` prior revisions (plus the current).
    pub fn compact(&self, run_id: &str, keep_revisions: usize) -> anyhow::Result<()> {
        let latest = self
            .snapshot(run_id)?
            .map(|snap| snap.revision)
            .unwrap_or(0);
        let keep = keep_revisions as u64;
        if latest > keep {
            let delete_before = latest - keep;
            self.lease.delete_snapshots_before(run_id, delete_before)?;
        }
        Ok(())
    }

    /// Number of retained prior revisions for `run_id` (excludes current).
    pub fn retained_revisions(&self, run_id: &str) -> usize {
        let revisions = self.lease.list_revisions(run_id).unwrap_or_default();
        revisions.len().saturating_sub(1)
    }
}

// ---------------------------------------------------------------------------
// Serialization helpers
// ---------------------------------------------------------------------------

/// Deserialize a persisted snapshot, validating the schema version and failing
/// loudly on corruption or unknown versions.
fn deserialize_snapshot(bytes: &[u8]) -> anyhow::Result<WorkingContextSnapshot> {
    let persisted: PersistedSnapshot = serde_json::from_slice(bytes).map_err(|e| {
        anyhow::anyhow!("corrupt working-context snapshot (deserialize failed): {e}")
    })?;

    match persisted
        .schema_version
        .cmp(&PERSISTED_SNAPSHOT_SCHEMA_VERSION)
    {
        std::cmp::Ordering::Equal => Ok(persisted.snapshot),
        std::cmp::Ordering::Greater => {
            anyhow::bail!(
                "working-context snapshot was written by a newer version \
                 (schema {}); this build expects version {}",
                persisted.schema_version,
                PERSISTED_SNAPSHOT_SCHEMA_VERSION
            )
        }
        std::cmp::Ordering::Less => {
            anyhow::bail!(
                "working-context snapshot uses unsupported legacy schema version {}; \
                 current version is {}",
                persisted.schema_version,
                PERSISTED_SNAPSHOT_SCHEMA_VERSION
            )
        }
    }
}

fn empty_snapshot(now_ms: i64) -> WorkingContextSnapshot {
    WorkingContextSnapshot {
        version: WORKING_CONTEXT_SNAPSHOT_VERSION,
        revision: 0,
        watermark: watermark(now_ms, &empty_content()),
        created_at_ms: now_ms,
        goal: None,
        constraints: Vec::new(),
        plan: Vec::new(),
        progress: ProgressSummary::default(),
        decisions: Vec::new(),
        blockers: Vec::new(),
        open_questions: Vec::new(),
        next_actions: Vec::new(),
        artifact_refs: Vec::new(),
        history_refs: Vec::new(),
        memory_refs: Vec::new(),
        unresolved_effects: Vec::new(),
    }
}

/// Compute [`ProgressSummary`] from a plan's steps.
pub fn summarize_progress(plan: &[PlanStep]) -> ProgressSummary {
    let total = plan.len();
    let completed = plan
        .iter()
        .filter(|s| s.status == StepStatus::Completed)
        .count();
    let in_progress = plan
        .iter()
        .filter(|s| s.status == StepStatus::InProgress)
        .count();
    let blocked = plan
        .iter()
        .filter(|s| s.status == StepStatus::Blocked)
        .count();
    let percent_complete = if total == 0 {
        0.0
    } else {
        completed as f32 / total as f32
    };
    ProgressSummary {
        steps_total: total,
        steps_completed: completed,
        steps_in_progress: in_progress,
        steps_blocked: blocked,
        percent_complete,
    }
}

fn clamp_summary(summary: Option<String>) -> Option<String> {
    let summary = summary?;
    let clamped = crate::bounded_text(
        &summary,
        miumiu_contracts::working_context::REF_SUMMARY_MAX_BYTES,
    );
    if clamped.len() == summary.len() {
        Some(summary)
    } else {
        Some(clamped.to_string())
    }
}

/// Build a watermark of the form `"<ms>:<content-blake3-hex>"`. Two snapshots
/// at the same clock but with different content produce different watermarks.
pub fn watermark(now_ms: i64, content: &SnapshotContent<'_>) -> String {
    let bytes = serde_json::to_vec(content).unwrap_or_default();
    let digest = blake3::hash(&bytes);
    format!("{now_ms}:{}", digest.to_hex())
}

/// Canonical, content-only projection of a snapshot (excludes `version`,
/// `revision`, `watermark`, `created_at_ms`) so the watermark reacts to data
/// edits rather than to revision bookkeeping.
#[derive(serde::Serialize)]
struct SnapshotContent<'a> {
    goal: &'a Option<String>,
    constraints: &'a [String],
    plan: &'a [PlanStep],
    progress: &'a ProgressSummary,
    decisions: &'a [DecisionRecord],
    blockers: &'a [Blocker],
    open_questions: &'a [String],
    next_actions: &'a [ActionItem],
    artifact_refs: &'a [ArtifactRef],
    history_refs: &'a [HistoryRef],
    memory_refs: &'a [MemoryRef],
    unresolved_effects: &'a [UnresolvedEffect],
}

fn content_of(s: &WorkingContextSnapshot) -> SnapshotContent<'_> {
    SnapshotContent {
        goal: &s.goal,
        constraints: &s.constraints,
        plan: &s.plan,
        progress: &s.progress,
        decisions: &s.decisions,
        blockers: &s.blockers,
        open_questions: &s.open_questions,
        next_actions: &s.next_actions,
        artifact_refs: &s.artifact_refs,
        history_refs: &s.history_refs,
        memory_refs: &s.memory_refs,
        unresolved_effects: &s.unresolved_effects,
    }
}

fn empty_content() -> SnapshotContent<'static> {
    const EMPTY_PROGRESS: ProgressSummary = ProgressSummary {
        steps_total: 0,
        steps_completed: 0,
        steps_in_progress: 0,
        steps_blocked: 0,
        percent_complete: 0.0,
    };
    SnapshotContent {
        goal: &None,
        constraints: &[],
        plan: &[],
        progress: &EMPTY_PROGRESS,
        decisions: &[],
        blockers: &[],
        open_questions: &[],
        next_actions: &[],
        artifact_refs: &[],
        history_refs: &[],
        memory_refs: &[],
        unresolved_effects: &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::working_context::{ActionPriority, EffectStatus};
    use std::sync::atomic::{AtomicI64, Ordering};

    #[derive(Clone)]
    struct Clock(Arc<AtomicI64>);
    impl Clock {
        fn new(start: i64) -> Self {
            Self(Arc::new(AtomicI64::new(start)))
        }
        fn set(&self, v: i64) {
            self.0.store(v, Ordering::SeqCst);
        }
        fn next(&self) -> i64 {
            self.0.fetch_add(1, Ordering::SeqCst)
        }
    }

    fn step(id: &str, status: StepStatus) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            description: format!("step {id}"),
            status,
            depends_on: Vec::new(),
        }
    }

    // ── Existing tests (preserved from v1) ────────────────────────────

    #[test]
    fn working_context_snapshot_serialization_roundtrip() {
        let snap = WorkingContextSnapshot {
            version: WORKING_CONTEXT_SNAPSHOT_VERSION,
            revision: 7,
            watermark: "1700000000000:abcdef".to_string(),
            created_at_ms: 1700000000000,
            goal: Some("ship feature B3".to_string()),
            constraints: vec!["no secrets in logs".to_string()],
            plan: vec![PlanStep {
                id: "s1".into(),
                description: "define types".into(),
                status: StepStatus::Completed,
                depends_on: vec![],
            }],
            progress: ProgressSummary {
                steps_total: 1,
                steps_completed: 1,
                steps_in_progress: 0,
                steps_blocked: 0,
                percent_complete: 1.0,
            },
            decisions: vec![DecisionRecord {
                id: "d1".into(),
                title: "choose in-memory".into(),
                rationale: "low risk".into(),
                decided_at_ms: 1700000000000,
                alternatives: vec!["persistent".into()],
                chosen: "in-memory".into(),
            }],
            blockers: vec![Blocker {
                id: "b1".into(),
                description: "waiting on review".into(),
                blocking_step_ids: vec!["s1".into()],
                since_ms: 1700000000000,
            }],
            open_questions: vec!["what about persistence".into()],
            next_actions: vec![ActionItem {
                id: "a1".into(),
                description: "write tests".into(),
                priority: ActionPriority::High,
                assigned_to: None,
            }],
            artifact_refs: vec![ArtifactRef {
                id: "art1".into(),
                kind: "file".into(),
                uri: "file:///tmp/x.md".into(),
                description: None,
                content_digest: Some([7u8; 32]),
            }],
            history_refs: vec![HistoryRef {
                turn_id: "turn-9".into(),
                sequence: 9,
                summary: Some("user asked for B3".into()),
                timestamp_ms: 1700000000000,
            }],
            memory_refs: vec![MemoryRef {
                memory_id: "mem-1".into(),
                kind: "fact".into(),
                summary: Some("prefers rust".into()),
                source: None,
            }],
            unresolved_effects: vec![UnresolvedEffect {
                effect_id: "e1".into(),
                description: "CI run".into(),
                status: EffectStatus::Pending,
                since_ms: 1700000000000,
            }],
        };
        let json = serde_json::to_string(&snap).unwrap();
        let back: WorkingContextSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(back.revision, 7);
        assert_eq!(back.goal.as_deref(), Some("ship feature B3"));
        assert_eq!(back.artifact_refs[0].content_digest, Some([7u8; 32]));
        assert_eq!(back.history_refs[0].turn_id, "turn-9");
        assert_eq!(back.memory_refs[0].kind, "fact");
    }

    #[test]
    fn working_context_snapshot_revision_monotonic() {
        let clock = Clock::new(1_000);
        let store = WorkingContextStore::with_clock({
            let c = clock.clone();
            move || c.next()
        });
        assert!(store.snapshot("test").unwrap().is_none());
        let first = store
            .update(
                "test",
                SnapshotPatch {
                    goal: Some(Some("g1".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(first.revision, 1);
        let second = store
            .update(
                "test",
                SnapshotPatch {
                    goal: Some(Some("g2".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(second.revision, 2);
        assert_eq!(store.snapshot("test").unwrap().unwrap().revision, 2);
    }

    #[test]
    fn working_context_refs_are_readable_identifiers() {
        let artifact = ArtifactRef {
            id: "art-1".into(),
            kind: "file".into(),
            uri: "file:///tmp/plan.md".into(),
            description: None,
            content_digest: None,
        };
        let history = HistoryRef {
            turn_id: "turn-42".into(),
            sequence: 42,
            summary: None,
            timestamp_ms: 1,
        };
        let memory = MemoryRef {
            memory_id: "mem-7".into(),
            kind: "preference".into(),
            summary: None,
            source: None,
        };
        assert!(!artifact.id.is_empty());
        assert!(!artifact.kind.is_empty());
        assert!(!artifact.uri.is_empty());
        assert!(artifact.uri.starts_with("file://"));
        assert!(!history.turn_id.is_empty());
        assert!(history.sequence > 0);
        assert!(!memory.memory_id.is_empty());
        assert!(!memory.kind.is_empty());
    }

    #[test]
    fn working_context_compact_preserves_history() {
        let clock = Clock::new(1_000);
        let backing = HistoryBacking::new();
        let store = WorkingContextStore::with_clock({
            let c = clock.clone();
            move || c.next()
        })
        .with_history_backing(backing);

        // Add a few revisions so the ring is non-trivial.
        for i in 0..5 {
            let patch = SnapshotPatch {
                history_refs: Some(vec![HistoryRef {
                    turn_id: format!("turn-{i}"),
                    sequence: i,
                    summary: Some(format!("turn {i}")),
                    timestamp_ms: i as i64,
                }]),
                ..Default::default()
            };
            store.update("test", patch).unwrap();
        }
        // Revisions 1..=5 are on disk; current is 5, so 4 prior revisions kept.
        assert_eq!(store.retained_revisions("test"), 4);
        // All turns are live in the backing.
        for i in 0..5 {
            assert!(store.history_backing().turn_exists(&format!("turn-{i}")));
        }

        // Compact to keep only 2 revisions.
        store.compact("test", 2).unwrap();
        assert_eq!(store.retained_revisions("test"), 2);

        // Crucially: compact never asked the backing to delete a turn.
        assert!(
            store.history_backing().deleted_turns().is_empty(),
            "compact must not delete underlying history"
        );
        for i in 0..5 {
            assert!(
                store.history_backing().turn_exists(&format!("turn-{i}")),
                "underlying history turns must survive compact"
            );
        }
    }

    #[test]
    fn working_context_snapshot_no_prompt_text_in_refs() {
        let clock = Clock::new(1_000);
        let store = WorkingContextStore::with_clock({
            let c = clock.clone();
            move || c.next()
        });
        // A "full prompt body" — far longer than REF_SUMMARY_MAX_BYTES.
        let fake_prompt = "USER PROMPT BODY: ".to_string() + &"lorem ipsum ".repeat(400);
        assert!(fake_prompt.len() > miumiu_contracts::working_context::REF_SUMMARY_MAX_BYTES);
        let original_repeats = fake_prompt.matches("lorem ipsum").count();

        let updated = store
            .update(
                "test",
                SnapshotPatch {
                    history_refs: Some(vec![HistoryRef {
                        turn_id: "turn-1".into(),
                        sequence: 1,
                        summary: Some(fake_prompt),
                        timestamp_ms: 1,
                    }]),
                    memory_refs: Some(vec![MemoryRef {
                        memory_id: "mem-1".into(),
                        kind: "fact".into(),
                        summary: Some("SHORT".into()),
                        source: None,
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();

        let stored_summary = updated.history_refs[0].summary.as_deref().unwrap();
        assert!(
            stored_summary.len() <= miumiu_contracts::working_context::REF_SUMMARY_MAX_BYTES,
            "summary must be clamped to the ref summary byte limit"
        );
        // The body must be truncated: 400 repetitions in, far fewer survive.
        let stored_repeats = stored_summary.matches("lorem ipsum").count();
        assert!(
            stored_repeats < original_repeats,
            "the long prompt body must be truncated, repeats {stored_repeats}/{original_repeats}"
        );
        // Short summaries are preserved verbatim.
        assert_eq!(updated.memory_refs[0].summary.as_deref(), Some("SHORT"));
    }

    #[test]
    fn working_context_watermark_changes_with_data() {
        // Fixed clock: only content changes the watermark.
        let clock = Clock::new(5_000);
        let store = WorkingContextStore::with_clock({
            let c = clock.clone();
            move || c.next()
        });
        clock.set(5_000);
        let a = store
            .update(
                "test",
                SnapshotPatch {
                    goal: Some(Some("goal A".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        clock.set(5_000); // hold the clock constant
        let b = store
            .update(
                "test",
                SnapshotPatch {
                    goal: Some(Some("goal B".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_ne!(a.watermark, b.watermark);
        assert!(a.watermark.starts_with("5000:"));
    }

    #[test]
    fn working_context_progress_calculation() {
        let plan = vec![
            step("s1", StepStatus::Completed),
            step("s2", StepStatus::Completed),
            step("s3", StepStatus::InProgress),
            step("s4", StepStatus::Blocked),
        ];
        let p = summarize_progress(&plan);
        assert_eq!(p.steps_total, 4);
        assert_eq!(p.steps_completed, 2);
        assert_eq!(p.steps_in_progress, 1);
        assert_eq!(p.steps_blocked, 1);
        assert!((p.percent_complete - 0.5).abs() < f32::EPSILON);

        let empty = summarize_progress(&[]);
        assert_eq!(empty.steps_total, 0);
        assert_eq!(empty.percent_complete, 0.0);
    }

    // ── New persistence tests ───────────────────────────────────────────

    #[test]
    fn persistent_store_survives_restart() {
        let clock = Clock::new(1_000);
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let run_id = "restart-test";

        // First store instance: write two revisions.
        {
            let store = WorkingContextStore::persistent(lease.clone(), {
                let c = clock.clone();
                move || c.next()
            })
            .unwrap();
            assert!(store.snapshot(run_id).unwrap().is_none());
            store
                .update(
                    run_id,
                    SnapshotPatch {
                        goal: Some(Some("persisted goal".into())),
                        ..Default::default()
                    },
                )
                .unwrap();
            let second = store
                .update(
                    run_id,
                    SnapshotPatch {
                        goal: Some(Some("updated goal".into())),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(second.revision, 2);
        }

        // Simulate restart: new store instance on the same lease.
        {
            let store = WorkingContextStore::persistent(lease.clone(), {
                let c = clock.clone();
                move || c.next()
            })
            .unwrap();
            let snap = store.snapshot(run_id).unwrap().unwrap();
            assert_eq!(snap.revision, 2, "revision must survive restart");
            assert_eq!(snap.goal.as_deref(), Some("updated goal"));
        }
    }

    #[test]
    fn cas_conflict_returns_error() {
        let clock = Clock::new(1_000);
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let run_id = "cas-test";

        // Store A: writes revision 1.
        let store_a = WorkingContextStore::persistent(lease.clone(), {
            let c = clock.clone();
            move || c.next()
        })
        .unwrap();
        store_a
            .update(
                run_id,
                SnapshotPatch {
                    goal: Some(Some("from A".into())),
                    ..Default::default()
                },
            )
            .unwrap();

        // Store B was constructed before A's write (stale cache at rev 0).
        // We simulate this by constructing B after A wrote, but B's cache is
        // loaded from the lease... so instead we manually corrupt the state.
        // The real CAS conflict scenario: two stores loaded at the same time.
        let store_b = WorkingContextStore::persistent(lease.clone(), {
            let c = clock.clone();
            move || c.next()
        })
        .unwrap();
        // Force store_b to cache revision 1 (stale) before A advances the lease.
        assert_eq!(store_b.snapshot(run_id).unwrap().unwrap().revision, 1);
        // Now A writes revision 2.
        store_a
            .update(
                run_id,
                SnapshotPatch {
                    goal: Some(Some("from A v2".into())),
                    ..Default::default()
                },
            )
            .unwrap();

        // B's cache still holds revision 1, so it CASes expecting rev 1 while the
        // lease is already at rev 2. CAS must fail.
        let result = store_b.update(
            run_id,
            SnapshotPatch {
                goal: Some(Some("from B".into())),
                ..Default::default()
            },
        );
        assert!(result.is_err(), "CAS conflict must return an error");
        assert!(
            result.unwrap_err().to_string().contains("CAS conflict"),
            "error should mention CAS conflict"
        );
    }

    #[test]
    fn corrupt_data_returns_error_not_panic() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let run_id = "corrupt-test";

        // Write garbage bytes directly to the lease.
        lease
            .put_snapshot(run_id, 1, b"this is not valid json")
            .unwrap();

        // Construction is lazy: the corrupt bytes are only read on first access.
        // An update forces a load and must surface the error, not panic.
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let result = store.update(run_id, SnapshotPatch::default());
        assert!(result.is_err());
        let err = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error for corrupt data"),
        };
        assert!(
            err.contains("corrupt") || err.contains("deserialize"),
            "expected corrupt-data error, got: {err}"
        );
    }

    #[test]
    fn newer_schema_version_returns_error() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let run_id = "schema-test";

        // Manually craft a persisted snapshot with a higher schema_version.
        let fake = serde_json::json!({
            "schema_version": 999,
            "snapshot": {
                "version": 1,
                "revision": 1,
                "watermark": "x:y",
                "created_at_ms": 0,
                "goal": null,
                "constraints": [],
                "plan": [],
                "progress": {"steps_total": 0, "steps_completed": 0,
                             "steps_in_progress": 0, "steps_blocked": 0,
                             "percent_complete": 0.0},
                "decisions": [],
                "blockers": [],
                "open_questions": [],
                "next_actions": [],
                "artifact_refs": [],
                "history_refs": [],
                "memory_refs": [],
                "unresolved_effects": []
            }
        });
        lease
            .put_snapshot(run_id, 1, &serde_json::to_vec(&fake).unwrap())
            .unwrap();

        // Lazy construction: first update forces the read and surfaces the error.
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let result = store.update(run_id, SnapshotPatch::default());
        assert!(result.is_err());
        let err = match result {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected error for newer schema version"),
        };
        assert!(
            err.contains("newer version") || err.contains("schema 999"),
            "expected newer-version error, got: {err}"
        );
    }

    #[test]
    fn compact_preserves_history_backing() {
        let clock = Clock::new(1_000);
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let run_id = "compact-history-test";

        let backing = HistoryBacking::new();
        let store = WorkingContextStore::persistent(lease.clone(), {
            let c = clock.clone();
            move || c.next()
        })
        .unwrap()
        .with_history_backing(backing);

        // Add revisions with history refs.
        for i in 0..5 {
            store
                .update(
                    run_id,
                    SnapshotPatch {
                        history_refs: Some(vec![HistoryRef {
                            turn_id: format!("turn-{i}"),
                            sequence: i,
                            summary: None,
                            timestamp_ms: i as i64,
                        }]),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        // revision is now 5 (no revision-0 placeholder is written).
        assert_eq!(store.snapshot(run_id).unwrap().unwrap().revision, 5);
        assert_eq!(store.retained_revisions(run_id), 4);

        // Compact to keep 2 prior revisions.
        store.compact(run_id, 2).unwrap();
        assert_eq!(store.retained_revisions(run_id), 2);

        // History turns must all survive.
        for i in 0..5 {
            assert!(
                store.history_backing().turn_exists(&format!("turn-{i}")),
                "history turn {i} must survive compact"
            );
        }
        assert!(
            store.history_backing().deleted_turns().is_empty(),
            "compact must not delete history"
        );
    }

    #[test]
    fn empty_run_id_starts_at_revision_zero() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 42).unwrap();
        assert!(
            store.snapshot("fresh").unwrap().is_none(),
            "fresh run has no persisted revision yet"
        );
    }

    // ── P0-E: multi-run isolation / real updates / no fabricated goal ───────

    #[test]
    fn two_runs_are_isolated_in_one_store() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();

        store
            .update(
                "run-A",
                SnapshotPatch {
                    goal: Some(Some("goal for A".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .update(
                "run-B",
                SnapshotPatch {
                    goal: Some(Some("goal for B".into())),
                    ..Default::default()
                },
            )
            .unwrap();

        // Each run sees only its own goal.
        assert_eq!(
            store.snapshot("run-A").unwrap().unwrap().goal.as_deref(),
            Some("goal for A")
        );
        assert_eq!(
            store.snapshot("run-B").unwrap().unwrap().goal.as_deref(),
            Some("goal for B")
        );
        // And on-disk revisions are per-run.
        assert_eq!(store.snapshot("run-A").unwrap().unwrap().revision, 1);
        assert_eq!(store.snapshot("run-B").unwrap().unwrap().revision, 1);
    }

    #[test]
    fn multi_run_survives_restart() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        {
            let store = WorkingContextStore::persistent(lease.clone(), || 1_000).unwrap();
            store
                .update(
                    "restart-run",
                    SnapshotPatch {
                        goal: Some(Some("durable goal".into())),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        let reopened = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        assert_eq!(
            reopened
                .snapshot("restart-run")
                .unwrap()
                .unwrap()
                .goal
                .as_deref(),
            Some("durable goal")
        );
        // A different run has no data.
        assert!(reopened.snapshot("other-run").unwrap().is_none());
    }

    #[test]
    fn source_refs_roundtrip_after_update() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let updated = store
            .update(
                "refs-run",
                SnapshotPatch {
                    artifact_refs: Some(vec![ArtifactRef {
                        id: "art-1".into(),
                        kind: "file".into(),
                        uri: "file:///tmp/plan.md".into(),
                        description: None,
                        content_digest: Some([9u8; 32]),
                    }]),
                    history_refs: Some(vec![HistoryRef {
                        turn_id: "turn-1".into(),
                        sequence: 1,
                        summary: Some("a real turn".into()),
                        timestamp_ms: 1,
                    }]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.artifact_refs[0].uri, "file:///tmp/plan.md");
        assert_eq!(updated.artifact_refs[0].content_digest, Some([9u8; 32]));
        assert_eq!(updated.history_refs[0].turn_id, "turn-1");
        // Read back through the store.
        let readback = store.snapshot("refs-run").unwrap().unwrap();
        assert_eq!(readback.artifact_refs[0].content_digest, Some([9u8; 32]));
        assert_eq!(readback.history_refs[0].turn_id, "turn-1");
    }

    #[test]
    fn missing_goal_is_left_absent_not_fabricated() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        // A fresh run with no goal must not invent one.
        let empty = store.snapshot("fresh-run").unwrap();
        assert!(
            empty.is_none(),
            "fresh run must be Ok(None), not an empty snapshot"
        );
        // No revision-0 placeholder file should have been written.
        assert!(store.retained_revisions("fresh-run") == 0);
    }

    // ── Blocker-2 regression: snapshot() must not silently downgrade errors ─

    #[test]
    fn snapshot_returns_ok_none_for_untouched_run() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let snap = store.snapshot("never-written").unwrap();
        assert!(
            snap.is_none(),
            "a run with no revisions must be Ok(None), not an empty snapshot"
        );
    }

    #[test]
    fn snapshot_returns_ok_some_for_normal_data() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        store
            .update(
                "ok-some",
                SnapshotPatch {
                    goal: Some(Some("real goal".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let snap = store
            .snapshot("ok-some")
            .unwrap()
            .expect("the run has one persisted revision");
        assert_eq!(snap.goal.as_deref(), Some("real goal"));
        assert_eq!(snap.revision, 1);
    }

    #[test]
    fn snapshot_returns_err_on_corrupt_bytes_not_empty() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        lease
            .put_snapshot("corrupt", 1, b"definitely not json")
            .unwrap();
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let result = store.snapshot("corrupt");
        let err = result.expect_err("corrupt bytes must surface as Err, not an empty snapshot");
        assert!(
            err.to_string().contains("corrupt") || err.to_string().contains("deserialize"),
            "expected corrupt-data error, got: {err}"
        );
    }

    #[test]
    fn snapshot_returns_err_on_unknown_schema_version() {
        let lease: Arc<dyn WorkingContextStoreLease> = Arc::new(InMemoryWorkingContextLease::new());
        let fake = serde_json::json!({
            "schema_version": 999,
            "snapshot": {
                "version": 1, "revision": 1, "watermark": "x:y", "created_at_ms": 0,
                "goal": null, "constraints": [], "plan": [],
                "progress": {"steps_total": 0, "steps_completed": 0,
                             "steps_in_progress": 0, "steps_blocked": 0,
                             "percent_complete": 0.0},
                "decisions": [], "blockers": [], "open_questions": [],
                "next_actions": [], "artifact_refs": [], "history_refs": [],
                "memory_refs": [], "unresolved_effects": []
            }
        });
        lease
            .put_snapshot("schema-bad", 1, &serde_json::to_vec(&fake).unwrap())
            .unwrap();
        let store = WorkingContextStore::persistent(lease, || 1_000).unwrap();
        let result = store.snapshot("schema-bad");
        let err = result.expect_err("unknown schema version must surface as Err");
        assert!(
            err.to_string().contains("newer version") || err.to_string().contains("schema 999"),
            "expected newer-version error, got: {err}"
        );
    }
}
