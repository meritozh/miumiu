//! Shadow Planner (feature B4).
//!
//! The shadow planner turns a [`WorkingContextSnapshot`] into a parallel
//! [`ShadowManifest`] describing an *experimental* working-context layout. It
//! is a side-channel:
//!
//! * It never mutates the production prompt, model request, or the production
//!   snapshot it is handed — everything works on a clone.
//! * It reports what would differ (sections, token estimate, prefix
//!   stability, per-segment digests).
//! * It records only metadata through [`ShadowMetricsSink`] and `tracing`:
//!   token counts, section names, digests. Prompt bodies, tool payloads and
//!   credentials never reach a metric label or log field.
//!
//! NOTE: [`UsageSource`] and [`SegmentDigestView`] now come from
//! `miumiu-contracts` (B5 usage estimation and B2 prompt-segment contracts).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use miumiu_contracts::llm::UsageSource;
use miumiu_contracts::prompts::SegmentDigestView;
use miumiu_contracts::WorkingContextSnapshot;

// ---------------------------------------------------------------------------
// Shadow manifest types
// ---------------------------------------------------------------------------

/// A parallel, experimental working-context manifest. Never feeds the model.
#[derive(Debug, Clone)]
pub struct ShadowManifest {
    pub snapshot: WorkingContextSnapshot,
    pub generated_at_ms: i64,
    /// Monotonic per-planner generation counter.
    pub generation_revision: u64,
    pub differences_from_production: ManifestDiff,
    pub token_estimate: TokenEstimate,
    pub segment_digests: Vec<SegmentDigest>,
    pub prefix_stability: PrefixStability,
}

/// Section-level diff between shadow and production.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ManifestDiff {
    pub added_sections: Vec<String>,
    pub removed_sections: Vec<String>,
    pub modified_sections: Vec<String>,
    pub goal_changed: bool,
    pub plan_changed: bool,
    pub constraints_changed: bool,
}

/// Token bookkeeping for shadow vs production.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenEstimate {
    pub production_tokens: u64,
    pub shadow_tokens: u64,
    pub delta: i64,
    pub source: UsageSource,
}

/// Per-segment digest comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentDigest {
    pub kind: String,
    pub digest: [u8; 32],
    pub production_digest: Option<[u8; 32]>,
    pub changed: bool,
}

/// Whether the stable prefix (goal + constraints) is unchanged from production.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixStability {
    pub stable_prefix_digest: [u8; 32],
    pub production_prefix_digest: Option<[u8; 32]>,
    pub is_stable: bool,
}

// ---------------------------------------------------------------------------
// Metrics sink seam
// ---------------------------------------------------------------------------

/// Observation seam for shadow-planner metrics. Implementations receive only
/// metadata: a metric name, a numeric value, and small `(key, value)` labels
/// that are guaranteed to contain section names / kinds / enum tokens — never
/// prompt bodies, tool payloads, or credentials.
pub trait ShadowMetricsSink: Send + Sync {
    fn observe(&self, name: &str, value: f64, labels: &[(String, String)]);
}

/// A label/value pair captured by [`InMemoryShadowSink`].
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub name: String,
    pub value: f64,
    pub labels: Vec<(String, String)>,
}

/// In-memory sink used as the default and by tests. It records every
/// observation so tests can scan labels for forbidden content.
#[derive(Default, Clone)]
pub struct InMemoryShadowSink {
    inner: Arc<std::sync::Mutex<Vec<Observation>>>,
}

impl InMemoryShadowSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observations(&self) -> Vec<Observation> {
        self.inner.lock().unwrap().clone()
    }

    /// True if any observation name, numeric value, label key, or label value
    /// contains the given (forbidden) substring.
    pub fn contains_substring(&self, needle: &str) -> bool {
        let needle = needle.to_string();
        self.observations().iter().any(|o| {
            o.name.contains(&needle)
                || o.value.to_string().contains(&needle)
                || o.labels
                    .iter()
                    .any(|(k, v)| k.contains(&needle) || v.contains(&needle))
        })
    }
}

impl ShadowMetricsSink for InMemoryShadowSink {
    fn observe(&self, name: &str, value: f64, labels: &[(String, String)]) {
        self.inner.lock().unwrap().push(Observation {
            name: name.to_string(),
            value,
            labels: labels.to_vec(),
        });
    }
}

/// Sink that discards every observation (production default when no metrics
/// handle is wired in).
#[derive(Default, Clone)]
pub struct NoopShadowSink;
impl ShadowMetricsSink for NoopShadowSink {
    fn observe(&self, _name: &str, _value: f64, _labels: &[(String, String)]) {}
}

// NOTE: The adapter that forwarded observations into `plugin_metrics::Metrics`
// used to live here as `MetricsShadowSink`. It has moved into `plugin-metrics`
// itself (which implements `miumiu_contracts::observability::ShadowMetricObserver`)
// so that this ordinary plugin no longer depends on the metrics plugin's
// concrete `Metrics` type. The assembly layer (`plugin-runs` / `miumiu-bundle`)
// routes `ShadowIterationSink::observe_metric` straight through the narrow
// trait on the shared `Metrics` handle.

// ---------------------------------------------------------------------------
// Planner
// ---------------------------------------------------------------------------

/// Builds shadow manifests without touching production.
pub struct ShadowPlanner {
    generation_revision: AtomicU64,
    sink: Arc<dyn ShadowMetricsSink>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
}

impl Default for ShadowPlanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ShadowPlanner {
    /// A planner writing to a no-op sink, using the wall clock.
    pub fn new() -> Self {
        Self::with_sink(Arc::new(NoopShadowSink))
    }

    pub fn with_sink(sink: Arc<dyn ShadowMetricsSink>) -> Self {
        Self {
            generation_revision: AtomicU64::new(0),
            sink,
            now: Box::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }

    /// Injectable clock (tests).
    pub fn with_clock(
        sink: Arc<dyn ShadowMetricsSink>,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            generation_revision: AtomicU64::new(0),
            sink,
            now: Box::new(now),
        }
    }

    /// Current generation counter.
    pub fn generation_revision(&self) -> u64 {
        self.generation_revision.load(Ordering::SeqCst)
    }

    /// Generate a shadow manifest from the current production snapshot.
    ///
    /// `production` is borrowed immutably and never mutated. An optional
    /// `intent` describes the experimental change to trial; it is applied to
    /// a clone only.
    pub fn generate_shadow(
        &self,
        production: &WorkingContextSnapshot,
        intent: Option<&str>,
    ) -> anyhow::Result<ShadowManifest> {
        let mut shadow = production.clone();
        // Apply the experimental intent to the shadow clone only. A real
        // planner would propose a reorganized layout; here we append the
        // intent as an experimental constraint so the prefix visibly moves.
        if let Some(intent) = intent {
            if !intent.trim().is_empty() {
                shadow
                    .constraints
                    .push(format!("shadow-experimental: {}", intent.trim()));
            }
        }

        let generation_revision = self.generation_revision.fetch_add(1, Ordering::SeqCst) + 1;
        let generated_at_ms = (self.now)();

        let production_segments = segments_of(production);
        let shadow_segments = segments_of(&shadow);
        let segment_digests = align_segments(&production_segments, &shadow_segments);

        let production_prefix = prefix_digest(production);
        let shadow_prefix = prefix_digest(&shadow);
        let prefix_stability = PrefixStability {
            stable_prefix_digest: shadow_prefix,
            production_prefix_digest: Some(production_prefix),
            is_stable: shadow_prefix == production_prefix,
        };

        let differences_from_production = self.compare(&shadow, production);

        let production_tokens = estimate_tokens(production);
        let shadow_tokens = estimate_tokens(&shadow);
        let token_estimate = TokenEstimate {
            production_tokens,
            shadow_tokens,
            delta: shadow_tokens as i64 - production_tokens as i64,
            source: UsageSource::Heuristic,
        };

        Ok(ShadowManifest {
            snapshot: shadow,
            generated_at_ms,
            generation_revision,
            differences_from_production,
            token_estimate,
            segment_digests,
            prefix_stability,
        })
    }

    /// Diff an experimental shadow snapshot against the production snapshot.
    /// Pure: does not record metrics or mutate either input.
    pub fn compare(
        &self,
        shadow: &WorkingContextSnapshot,
        production: &WorkingContextSnapshot,
    ) -> ManifestDiff {
        let production_map = present_section_digests(production);
        let shadow_map = present_section_digests(shadow);

        let mut added_sections = Vec::new();
        let mut removed_sections = Vec::new();
        let mut modified_sections = Vec::new();

        for (name, shadow_digest) in &shadow_map {
            match production_map.get(name) {
                None => added_sections.push(name.clone()),
                Some(prod_digest) if *prod_digest != *shadow_digest => {
                    modified_sections.push(name.clone());
                }
                Some(_) => {}
            }
        }
        for name in production_map.keys() {
            if !shadow_map.contains_key(name) {
                removed_sections.push(name.clone());
            }
        }
        added_sections.sort();
        removed_sections.sort();
        modified_sections.sort();

        let digest_of = |s: &WorkingContextSnapshot, section: &str| {
            section_digests(s).remove(section).unwrap_or([0u8; 32])
        };
        let goal_changed = digest_of(shadow, "goal") != digest_of(production, "goal");
        let plan_changed = digest_of(shadow, "plan") != digest_of(production, "plan");
        let constraints_changed =
            digest_of(shadow, "constraints") != digest_of(production, "constraints");

        ManifestDiff {
            added_sections,
            removed_sections,
            modified_sections,
            goal_changed,
            plan_changed,
            constraints_changed,
        }
    }

    /// Record shadow-manifest metrics through the sink and a metadata-only
    /// tracing span. Never logs prompt bodies, tool payloads, or credentials.
    pub fn record_metrics(&self, manifest: &ShadowManifest) -> anyhow::Result<()> {
        let t = &manifest.token_estimate;
        let labels = |extra: &[(&str, String)]| -> Vec<(String, String)> {
            let mut v = Vec::with_capacity(1 + extra.len());
            v.push(("source".to_string(), usage_source_token(t.source)));
            for (k, val) in extra {
                v.push((k.to_string(), val.clone()));
            }
            v
        };

        self.sink.observe(
            "shadow.planner.tokens.production",
            t.production_tokens as f64,
            &labels(&[]),
        );
        self.sink.observe(
            "shadow.planner.tokens.shadow",
            t.shadow_tokens as f64,
            &labels(&[]),
        );
        self.sink
            .observe("shadow.planner.tokens.delta", t.delta as f64, &labels(&[]));
        self.sink.observe(
            "shadow.planner.prefix.stable",
            if manifest.prefix_stability.is_stable {
                1.0
            } else {
                0.0
            },
            &labels(&[]),
        );
        self.sink.observe(
            "shadow.planner.sections.added",
            manifest.differences_from_production.added_sections.len() as f64,
            &labels(&[]),
        );
        self.sink.observe(
            "shadow.planner.sections.removed",
            manifest.differences_from_production.removed_sections.len() as f64,
            &labels(&[]),
        );
        self.sink.observe(
            "shadow.planner.sections.modified",
            manifest.differences_from_production.modified_sections.len() as f64,
            &labels(&[]),
        );
        for seg in &manifest.segment_digests {
            self.sink.observe(
                "shadow.planner.segment.changed",
                if seg.changed { 1.0 } else { 0.0 },
                &labels(&[("kind", seg.kind.clone())]),
            );
        }

        // Metadata-only structured log: counts and section names only.
        tracing::info!(
            shadow_revision = manifest.generation_revision,
            production_tokens = t.production_tokens,
            shadow_tokens = t.shadow_tokens,
            token_delta = t.delta,
            prefix_stable = manifest.prefix_stability.is_stable,
            added = manifest.differences_from_production.added_sections.len(),
            removed = manifest.differences_from_production.removed_sections.len(),
            modified = manifest.differences_from_production.modified_sections.len(),
            "shadow planner manifest generated (metadata only)"
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// The sections that make up a working-context snapshot, in canonical order.
/// `kind` values are the only strings allowed in metric labels / logs.
fn section_names() -> &'static [&'static str] {
    &[
        "goal",
        "constraints",
        "plan",
        "decisions",
        "blockers",
        "open_questions",
        "next_actions",
        "artifact_refs",
        "history_refs",
        "memory_refs",
        "unresolved_effects",
    ]
}

fn section_bytes(s: &WorkingContextSnapshot, name: &str) -> Vec<u8> {
    let value = match name {
        "goal" => serde_json::to_value(&s.goal),
        "constraints" => serde_json::to_value(&s.constraints),
        "plan" => serde_json::to_value(&s.plan),
        "decisions" => serde_json::to_value(&s.decisions),
        "blockers" => serde_json::to_value(&s.blockers),
        "open_questions" => serde_json::to_value(&s.open_questions),
        "next_actions" => serde_json::to_value(&s.next_actions),
        "artifact_refs" => serde_json::to_value(&s.artifact_refs),
        "history_refs" => serde_json::to_value(&s.history_refs),
        "memory_refs" => serde_json::to_value(&s.memory_refs),
        "unresolved_effects" => serde_json::to_value(&s.unresolved_effects),
        _ => Ok(serde_json::Value::Null),
    };
    value
        .map(|v| v.to_string().into_bytes())
        .unwrap_or_default()
}

/// Map of section name -> 32-byte blake3 digest.
fn section_digests(s: &WorkingContextSnapshot) -> std::collections::BTreeMap<String, [u8; 32]> {
    let mut map = std::collections::BTreeMap::new();
    for name in section_names() {
        let digest = blake3::hash(&section_bytes(s, name)).into();
        map.insert((*name).to_string(), digest);
    }
    map
}

/// True when a section carries no content (null, empty string, empty array or
/// empty object). Such sections are not considered "present" for diff purposes.
fn section_is_empty(s: &WorkingContextSnapshot, name: &str) -> bool {
    let value = match name {
        "goal" => serde_json::to_value(&s.goal),
        "constraints" => serde_json::to_value(&s.constraints),
        "plan" => serde_json::to_value(&s.plan),
        "decisions" => serde_json::to_value(&s.decisions),
        "blockers" => serde_json::to_value(&s.blockers),
        "open_questions" => serde_json::to_value(&s.open_questions),
        "next_actions" => serde_json::to_value(&s.next_actions),
        "artifact_refs" => serde_json::to_value(&s.artifact_refs),
        "history_refs" => serde_json::to_value(&s.history_refs),
        "memory_refs" => serde_json::to_value(&s.memory_refs),
        "unresolved_effects" => serde_json::to_value(&s.unresolved_effects),
        _ => Ok(serde_json::Value::Null),
    };
    match value {
        Ok(serde_json::Value::Null) => true,
        Ok(serde_json::Value::String(t)) => t.is_empty(),
        Ok(serde_json::Value::Array(a)) => a.is_empty(),
        Ok(serde_json::Value::Object(o)) => o.is_empty(),
        _ => false,
    }
}

/// Map of *present* (non-empty) section name -> 32-byte blake3 digest. Used to
/// compute added / removed / modified section diffs.
fn present_section_digests(
    s: &WorkingContextSnapshot,
) -> std::collections::BTreeMap<String, [u8; 32]> {
    let mut map = std::collections::BTreeMap::new();
    for name in section_names() {
        if section_is_empty(s, name) {
            continue;
        }
        let digest = blake3::hash(&section_bytes(s, name)).into();
        map.insert((*name).to_string(), digest);
    }
    map
}

/// The stable "prefix" of a snapshot: goal + constraints. This is the part
/// that should stay fixed across a single run.
fn prefix_digest(s: &WorkingContextSnapshot) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&section_bytes(s, "goal"));
    hasher.update(&section_bytes(s, "constraints"));
    hasher.finalize().into()
}

/// Build the per-segment digests list for a shadow snapshot, aligning each
/// shadow segment with the corresponding production segment digest.
fn align_segments(
    production: &[SegmentDigestView],
    shadow: &[SegmentDigestView],
) -> Vec<SegmentDigest> {
    production
        .iter()
        .map(|p| {
            let s = shadow.iter().find(|s| s.kind == p.kind);
            match s {
                Some(s) => SegmentDigest {
                    kind: s.kind.clone(),
                    digest: s.digest,
                    production_digest: Some(p.digest),
                    changed: s.digest != p.digest,
                },
                None => SegmentDigest {
                    kind: p.kind.clone(),
                    digest: p.digest,
                    production_digest: Some(p.digest),
                    changed: true,
                },
            }
        })
        .collect()
}

/// The digestable segments of a snapshot (one per working-context section).
pub fn segments_of(s: &WorkingContextSnapshot) -> Vec<SegmentDigestView> {
    section_names()
        .iter()
        .map(|name| SegmentDigestView {
            kind: (*name).to_string(),
            digest: blake3::hash(&section_bytes(s, name)).into(),
        })
        .collect()
}

/// Cheap heuristic token estimate: bytes / 4. Mirrors B5's `UsageEstimate`
/// surface until it lands.
fn estimate_tokens(s: &WorkingContextSnapshot) -> u64 {
    let bytes = serde_json::to_vec(s).map(|b| b.len()).unwrap_or(0);
    (bytes as u64) / 4
}

fn usage_source_token(source: UsageSource) -> String {
    match source {
        UsageSource::ProviderReported => "provider",
        UsageSource::TokenizerCounted => "tokenizer",
        UsageSource::ByteEstimated => "byte_estimator",
        UsageSource::Heuristic => "heuristic",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::working_context::{
        ActionItem, ActionPriority, HistoryRef, MemoryRef, PlanStep, ProgressSummary, StepStatus,
    };

    fn sample_snapshot(goal: Option<String>) -> WorkingContextSnapshot {
        WorkingContextSnapshot {
            version: 1,
            revision: 1,
            watermark: "test".into(),
            created_at_ms: 0,
            goal,
            constraints: vec!["constraint-1".into()],
            plan: vec![PlanStep {
                id: "s1".into(),
                description: "do s1".into(),
                status: StepStatus::Pending,
                depends_on: vec![],
            }],
            progress: ProgressSummary::default(),
            decisions: vec![],
            blockers: vec![],
            open_questions: vec!["question-a".into()],
            next_actions: vec![ActionItem {
                id: "a1".into(),
                description: "act".into(),
                priority: ActionPriority::Medium,
                assigned_to: None,
            }],
            artifact_refs: vec![],
            history_refs: vec![HistoryRef {
                turn_id: "turn-1".into(),
                sequence: 1,
                summary: Some("hi".into()),
                timestamp_ms: 0,
            }],
            memory_refs: vec![MemoryRef {
                memory_id: "mem-1".into(),
                kind: "fact".into(),
                summary: Some("prefers rust".into()),
                source: None,
            }],
            unresolved_effects: vec![],
        }
    }

    #[test]
    fn shadow_planner_does_not_modify_production() {
        let production = sample_snapshot(Some("original goal".into()));
        let before = production.clone();
        let planner = ShadowPlanner::new();
        let manifest = planner
            .generate_shadow(&production, Some("try relaxing constraint-1"))
            .unwrap();
        // Production input is untouched.
        assert_eq!(&production.goal, &before.goal);
        assert_eq!(production.constraints, before.constraints);
        // The shadow, however, carries the experimental constraint.
        assert!(manifest
            .snapshot
            .constraints
            .iter()
            .any(|c| c.starts_with("shadow-experimental:")));
    }

    #[test]
    fn shadow_planner_records_token_difference() {
        let production = sample_snapshot(Some("goal".into()));
        let planner = ShadowPlanner::new();
        let manifest = planner
            .generate_shadow(&production, Some("bigger plan please"))
            .unwrap();
        let t = manifest.token_estimate;
        assert_eq!(t.source, UsageSource::Heuristic);
        assert!(t.production_tokens > 0);
        assert!(t.shadow_tokens >= t.production_tokens);
        assert_eq!(t.delta, t.shadow_tokens as i64 - t.production_tokens as i64);
    }

    #[test]
    fn shadow_planner_prefix_stability_detection() {
        let production = sample_snapshot(Some("stable goal".into()));
        let planner = ShadowPlanner::new();

        // No intent: nothing touches goal/constraints -> prefix stable.
        let unchanged = planner.generate_shadow(&production, None).unwrap();
        assert!(unchanged.prefix_stability.is_stable);
        assert_eq!(
            unchanged.prefix_stability.production_prefix_digest,
            Some(unchanged.prefix_stability.stable_prefix_digest)
        );

        // An intent mutates the constraint prefix -> not stable.
        let changed = planner
            .generate_shadow(&production, Some("relax a constraint"))
            .unwrap();
        assert!(!changed.prefix_stability.is_stable);
        assert_ne!(
            changed.prefix_stability.stable_prefix_digest,
            changed.prefix_stability.production_prefix_digest.unwrap()
        );
    }

    #[test]
    fn shadow_planner_manifest_diff_sections() {
        let production = WorkingContextSnapshot {
            goal: Some("g".into()),
            constraints: vec!["c1".into()],
            open_questions: vec!["q1".into()],
            next_actions: vec![],
            ..sample_snapshot(Some("g".into()))
        };
        let shadow = WorkingContextSnapshot {
            goal: Some("g changed".into()),
            constraints: vec!["c1".into()],
            open_questions: vec![],
            next_actions: vec![ActionItem {
                id: "a2".into(),
                description: "new action".into(),
                priority: ActionPriority::High,
                assigned_to: None,
            }],
            ..sample_snapshot(Some("g".into()))
        };
        let planner = ShadowPlanner::new();
        let diff = planner.compare(&shadow, &production);
        assert!(diff.added_sections.contains(&"next_actions".to_string()));
        assert!(diff
            .removed_sections
            .contains(&"open_questions".to_string()));
        assert!(diff.modified_sections.contains(&"goal".to_string()));
        assert!(diff.goal_changed);
        assert!(!diff.constraints_changed);
        // plan is identical in both.
        assert!(!diff.plan_changed);
    }

    #[test]
    fn shadow_planner_no_prompt_in_logs_or_metrics() {
        // A production snapshot that embeds a long fake prompt body in its goal.
        const FORBIDDEN: &str = "SUPER_SECRET_PROMPT_BODY_DO_NOT_LEAK_42";
        let production = sample_snapshot(Some(FORBIDDEN.into()));

        let sink = Arc::new(InMemoryShadowSink::new());
        let planner = ShadowPlanner::with_sink(sink.clone());
        let manifest = planner
            .generate_shadow(&production, Some(FORBIDDEN))
            .unwrap();
        planner.record_metrics(&manifest).unwrap();

        // The fake prompt text must never appear in any metric name, value,
        // label key, or label value.
        assert!(
            !sink.contains_substring(FORBIDDEN),
            "forbidden prompt text leaked into metrics: {:?}",
            sink.observations()
        );
        // But we did record real, metadata-only observations.
        let names: Vec<String> = sink.observations().into_iter().map(|o| o.name).collect();
        assert!(names.contains(&"shadow.planner.tokens.delta".to_string()));
        assert!(names.contains(&"shadow.planner.prefix.stable".to_string()));
    }

    #[test]
    fn shadow_planner_generation_revision_monotonic() {
        let production = sample_snapshot(Some("g".into()));
        let planner = ShadowPlanner::new();
        let a = planner.generate_shadow(&production, None).unwrap();
        let b = planner.generate_shadow(&production, None).unwrap();
        assert_eq!(a.generation_revision, 1);
        assert_eq!(b.generation_revision, 2);
        assert_eq!(planner.generation_revision(), 2);
    }

    #[test]
    fn shadow_planner_segment_digests_match_segments() {
        let production = sample_snapshot(Some("g".into()));
        let planner = ShadowPlanner::new();
        let manifest = planner.generate_shadow(&production, None).unwrap();

        let expected = segments_of(&manifest.snapshot);
        assert_eq!(manifest.segment_digests.len(), expected.len());
        for (got, want) in manifest.segment_digests.iter().zip(expected.iter()) {
            assert_eq!(got.kind, want.kind);
            assert_eq!(got.digest, want.digest);
            // No intent => nothing changed relative to production.
            assert!(!got.changed);
        }
    }
}
