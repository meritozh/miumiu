//! First-class semantic-memory integration over mmdb.
//!
//! `MemoryStore` remains the single public seam. mmdb owns native evidence,
//! graph provenance, access statistics, and lifecycle state; this module owns
//! MiuMiu's user-fact identity, reinforcement, tier, and retention policy.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use mmdb::core::{Content, Edge, MemoryNode, MemoryState, NodeKind};
use mmdb::{
    AuditContext, DreamRun, MaintenanceTrigger, ProjectionState, RecallRequest, RecallStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ulid::Ulid;

use crate::memory::store::{memory_node_id, MemoryStore};
use crate::memory::types::{JudgeScores, MemoryCandidate, MemoryRecord, MemoryStatus, MemoryTier};

pub const META_SCOPE: &str = "miumiu.scope";
pub const META_MEMORY_KEY: &str = "miumiu.memory_key";
pub const META_CONTENT_FINGERPRINT: &str = "miumiu.content_fingerprint";
pub const META_TIER: &str = "miumiu.tier";
pub const META_STATUS: &str = "miumiu.status";
pub const SCOPE_USER_FACT: &str = "user_fact";

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
// mmdb exposes cosine affinity in [0, 1] as `(1 + raw_cosine) / 2`.
// A normalized cutoff of 0.825 therefore enforces raw cosine >= 0.65.
const MIN_CONTEXT_VECTOR_SIMILARITY: f32 = 0.825;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    Miumiu,
    Dream,
    Native,
}

impl std::fmt::Display for MemorySource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Miumiu => "miumiu",
            Self::Dream => "dream",
            Self::Native => "native",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecalledMemory {
    /// Stable MiuMiu id for compatibility records, otherwise the native node id.
    pub memory_id: String,
    /// Always the mmdb node id. This is the canonical id for provenance and
    /// lifecycle operations on native/dreamed memories.
    pub node_id: String,
    pub node_kind: String,
    pub content: String,
    pub summary: Option<String>,
    pub tier: MemoryTier,
    pub source_type: String,
    pub source: MemorySource,
    pub score: f32,
    pub lexical_score: Option<f32>,
    pub vector_score: Option<f32>,
    pub provenance: Vec<String>,
    pub conflicts: Vec<String>,
    pub verified: bool,
    pub reuse_count: u64,
    pub last_used_at_ts: Option<i64>,
    pub stability_score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallBatch {
    pub operation_id: String,
    pub status: String,
    pub memories: Vec<RecalledMemory>,
}

#[derive(Debug, Clone, Default)]
pub struct MemoryOperationContext {
    pub actor: Option<String>,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub reason: Option<String>,
}

impl MemoryOperationContext {
    pub(crate) fn audit(&self) -> AuditContext {
        let mut metadata = BTreeMap::new();
        if let Some(reason) = &self.reason {
            metadata.insert("reason".to_string(), reason.clone());
        }
        AuditContext {
            actor: self.actor.clone(),
            session_id: self.session_id.clone(),
            request_id: self.request_id.clone(),
            metadata,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RememberAction {
    Created,
    Reinforced,
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RememberOutcome {
    pub memory_id: String,
    pub action: RememberAction,
    pub superseded_ids: Vec<String>,
    pub mention_count: i64,
    pub tier: MemoryTier,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgetOutcome {
    pub requested_id: String,
    pub affected_ids: Vec<String>,
    pub already_inactive_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// New, unconfirmed facts expire after this much inactivity.
    pub short_ttl_ms: i64,
    /// Reinforced/useful facts receive a longer inactive window.
    pub middle_ttl_ms: i64,
    /// Derived dream memories have a bounded lifetime unless recalled.
    pub dreamed_ttl_ms: i64,
    /// Soft cap. Long-tier and identity-critical memories are protected.
    pub max_active_semantic_nodes: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            short_ttl_ms: 30 * DAY_MS,
            middle_ttl_ms: 180 * DAY_MS,
            dreamed_ttl_ms: 180 * DAY_MS,
            max_active_semantic_nodes: 10_000,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetentionReport {
    pub promoted_ids: Vec<String>,
    pub retracted_ids: Vec<String>,
    pub protected_overflow: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectionBackfillReport {
    pub projected: usize,
    pub failed: usize,
    pub already_ready: usize,
}

impl MemoryStore {
    /// Recall native mmdb evidence directly. Unlike the compatibility search
    /// path, this includes dreamed `Fact` and `Entity` nodes and preserves
    /// provenance/conflict evidence.
    pub async fn recall_memories(
        &self,
        query: &str,
        limit: usize,
        usage: Option<&MemoryOperationContext>,
    ) -> anyhow::Result<RecallBatch> {
        // Recall participates in the semantic lifecycle lock so a reader never
        // observes the new half of a correction before the old half is
        // superseded (or a retention sweep halfway through its retractions).
        let _guard = self.semantic_mutation_lock.lock().await;
        let mut request = RecallRequest::new(query);
        request.limit = limit;
        request.candidate_limit = limit.saturating_mul(5).max(limit);
        request.min_vector_similarity = Some(MIN_CONTEXT_VECTOR_SIMILARITY);
        request.filter.kinds = vec![NodeKind::Fact, NodeKind::Entity];
        request.filter.require_verified = true;
        request.filter.allow_unverified_metadata_keys = vec!["miumiu_record".to_string()];
        request.audit = usage.map_or_else(AuditContext::default, MemoryOperationContext::audit);

        let recalled = self.db().recall(request).await?;
        let ids = recalled
            .evidence
            .iter()
            .map(|evidence| evidence.node.id)
            .collect::<Vec<_>>();
        if let Some(context) = usage.filter(|_| !ids.is_empty()) {
            self.db().record_access(&ids, context.audit())?;
        }

        let mut memories = Vec::with_capacity(recalled.evidence.len());
        for evidence in recalled.evidence {
            let stats = self.db().access_stats(evidence.node.id)?;
            if let Some(memory) = recalled_memory(evidence, stats.as_ref()) {
                memories.push(memory);
            }
        }

        Ok(RecallBatch {
            operation_id: recalled.operation_id.to_string(),
            status: recall_status(&recalled.status),
            memories,
        })
    }

    /// Record usage for the final subset an upper layer actually consumed.
    /// Nodes that became inactive after retrieval are skipped.
    pub(crate) async fn record_memory_access(
        &self,
        node_ids: &[String],
        context: &MemoryOperationContext,
    ) -> anyhow::Result<()> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let now = chrono::Utc::now().timestamp_millis();
        let mut active_ids = Vec::new();
        for id in node_ids.iter().filter_map(|id| id.parse::<Ulid>().ok()) {
            if self.db().get(id)?.is_some_and(|node| node.is_valid_at(now)) {
                active_ids.push(id);
            }
        }
        if !active_ids.is_empty() {
            self.db().record_access(active_ids, context.audit())?;
        }
        Ok(())
    }

    /// Store one extracted fact or reinforce an existing canonical fact.
    /// Same-slot corrections create a new revision and supersede old claims;
    /// they never silently overwrite the evidence node.
    pub async fn remember_candidate(
        &self,
        candidate: &MemoryCandidate,
        scores: &JudgeScores,
        session_id: &str,
        origin_event_id: Option<&str>,
    ) -> anyhow::Result<RememberOutcome> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let content = candidate.content.trim();
        anyhow::ensure!(!content.is_empty(), "cannot remember empty content");

        let processed_at = chrono::Utc::now().timestamp_millis();
        let incoming_observation = self.observation_for_event(origin_event_id, processed_at)?;
        let fingerprint = content_fingerprint(content);
        let memory_key = candidate
            .metadata
            .get("memory_key")
            .and_then(Value::as_str)
            .and_then(normalize_memory_key);

        let mut exact = self.find_active_by_fingerprint(&fingerprint).await?;
        if !exact.is_empty() {
            let mut existing = exact.remove(0);
            normalize_evidence_ids(&mut existing);
            self.merge_exact_duplicates(&mut existing, exact).await?;

            let previous_observation = self.record_observation(&existing)?;
            let already_observed = origin_event_id.is_some_and(|event_id| {
                existing
                    .evidence_event_ids
                    .iter()
                    .any(|stored| stored == event_id)
            });
            if !already_observed {
                existing.mention_count = existing.mention_count.saturating_add(1);
                merge_scores(&mut existing, scores);
                if let Some(event_id) = origin_event_id {
                    existing.evidence_event_ids.push(event_id.to_string());
                }
            }
            existing.last_seen_at_ts = existing.last_seen_at_ts.max(incoming_observation.at_ms);
            if incoming_observation >= previous_observation {
                if let Some(event_id) = origin_event_id {
                    existing.origin_event_id = Some(event_id.to_string());
                }
                existing.summary = candidate.summary.clone().or(existing.summary);
            }
            existing.memory_key = existing.memory_key.or(memory_key);
            existing.content_fingerprint = Some(fingerprint);
            existing.evidence_event_ids.sort();
            existing.evidence_event_ids.dedup();
            let reuse_count = existing.reuse_count.max(0) as u64;
            refresh_operational_fields(&mut existing, reuse_count, None);
            self.upsert_record_unlocked(&existing).await?;
            let resolution = self
                .supersede_competing_records(&existing, origin_event_id, processed_at, session_id)
                .await?;
            let action = if resolution.superseded_ids.is_empty() {
                RememberAction::Reinforced
            } else {
                RememberAction::Superseded
            };
            self.insert_audit_entry(
                if action == RememberAction::Superseded {
                    "memory_superseded"
                } else {
                    "memory_reinforced"
                },
                Some(&existing.memory_id),
                Some(json!({
                    "mention_count": resolution.winner.mention_count,
                    "tier": resolution.winner.tier.to_string(),
                    "session_id": session_id,
                    "superseded_ids": resolution.superseded_ids,
                    "writeback_retry": already_observed,
                })),
                "writeback",
            )
            .await;
            return Ok(RememberOutcome {
                memory_id: resolution.winner.memory_id,
                action,
                superseded_ids: resolution.superseded_ids,
                mention_count: resolution.winner.mention_count,
                tier: resolution.winner.tier,
            });
        }

        let memory_id = Ulid::new().to_string();
        let mut record = MemoryRecord {
            memory_id: memory_id.clone(),
            kind: candidate.kind,
            content: content.to_string(),
            summary: candidate.summary.clone(),
            memory_key,
            content_fingerprint: Some(fingerprint),
            evidence_event_ids: origin_event_id.map(str::to_string).into_iter().collect(),
            merged_memory_ids: Vec::new(),
            tier: MemoryTier::Short,
            status: MemoryStatus::Active,
            source_type: candidate.source_type.clone(),
            importance_score: scores.importance_score,
            core_identity_score: scores.core_identity_score,
            mention_count: 1,
            reuse_count: 0,
            confidence: scores.confidence,
            stability_score: 0.0,
            contradiction_risk: scores.contradiction_risk,
            first_seen_at_ts: incoming_observation.at_ms,
            last_seen_at_ts: incoming_observation.at_ms,
            last_used_at_ts: None,
            origin_event_id: origin_event_id.map(str::to_string),
        };
        refresh_operational_fields(&mut record, 0, None);
        self.upsert_record_unlocked(&record).await?;
        let resolution = self
            .supersede_competing_records(&record, origin_event_id, processed_at, session_id)
            .await?;

        let action = if resolution.superseded_ids.is_empty() {
            RememberAction::Created
        } else {
            RememberAction::Superseded
        };
        self.insert_audit_entry(
            match action {
                RememberAction::Created => "memory_created",
                RememberAction::Superseded => "memory_superseded",
                RememberAction::Reinforced => unreachable!(),
            },
            Some(&record.memory_id),
            Some(json!({
                "kind": record.kind.to_string(),
                "tier": record.tier.to_string(),
                "importance": record.importance_score,
                "session_id": session_id,
                "superseded_ids": resolution.superseded_ids,
            })),
            "writeback",
        )
        .await;

        Ok(RememberOutcome {
            memory_id: resolution.winner.memory_id,
            action,
            superseded_ids: resolution.superseded_ids,
            mention_count: resolution.winner.mention_count,
            tier: resolution.winner.tier,
        })
    }

    async fn merge_exact_duplicates(
        &self,
        canonical: &mut MemoryRecord,
        duplicates: Vec<MemoryRecord>,
    ) -> anyhow::Result<()> {
        let canonical_node_id = memory_node_id(&canonical.memory_id);
        if let Some(stats) = self.db().access_stats(canonical_node_id)? {
            refresh_operational_fields(
                canonical,
                stats.access_count,
                Some(stats.last_accessed_at_ms),
            );
        }
        for mut duplicate in duplicates {
            if duplicate.memory_id == canonical.memory_id {
                continue;
            }
            normalize_evidence_ids(&mut duplicate);
            if !canonical
                .merged_memory_ids
                .iter()
                .any(|id| id == &duplicate.memory_id)
            {
                canonical.mention_count = canonical
                    .mention_count
                    .saturating_add(duplicate.mention_count.max(1));
                let duplicate_access = self
                    .db()
                    .access_stats(memory_node_id(&duplicate.memory_id))?;
                let duplicate_reuse =
                    duplicate_access
                        .as_ref()
                        .map_or(duplicate.reuse_count.max(0), |stats| {
                            duplicate
                                .reuse_count
                                .max(stats.access_count.min(i64::MAX as u64) as i64)
                        });
                canonical.reuse_count = canonical.reuse_count.saturating_add(duplicate_reuse);
                canonical.last_used_at_ts = match (
                    canonical.last_used_at_ts,
                    duplicate
                        .last_used_at_ts
                        .or_else(|| duplicate_access.map(|stats| stats.last_accessed_at_ms)),
                ) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    (left, right) => left.or(right),
                };
                canonical.first_seen_at_ts =
                    canonical.first_seen_at_ts.min(duplicate.first_seen_at_ts);
                canonical.last_seen_at_ts =
                    canonical.last_seen_at_ts.max(duplicate.last_seen_at_ts);
                canonical.importance_score =
                    canonical.importance_score.max(duplicate.importance_score);
                canonical.core_identity_score = canonical
                    .core_identity_score
                    .max(duplicate.core_identity_score);
                canonical.confidence = canonical.confidence.max(duplicate.confidence);
                canonical.contradiction_risk = canonical
                    .contradiction_risk
                    .min(duplicate.contradiction_risk);
                canonical.stability_score =
                    canonical.stability_score.max(duplicate.stability_score);
                canonical
                    .evidence_event_ids
                    .extend(duplicate.evidence_event_ids.iter().cloned());
                canonical
                    .merged_memory_ids
                    .push(duplicate.memory_id.clone());
                canonical.evidence_event_ids.sort();
                canonical.evidence_event_ids.dedup();
                canonical.merged_memory_ids.sort();
                canonical.merged_memory_ids.dedup();
                // Persist the merge marker before deactivating the duplicate.
                // A retry can therefore repair the graph/status without
                // double-counting its observations.
                self.upsert_record_unlocked(canonical).await?;
            }

            let duplicate_node_id = memory_node_id(&duplicate.memory_id);
            if let Some(stats) = self.db().merge_access_stats(
                canonical_node_id,
                [duplicate_node_id],
                MemoryOperationContext {
                    actor: Some("miumiu-writeback".to_string()),
                    reason: Some("duplicate_consolidation".to_string()),
                    ..Default::default()
                }
                .audit(),
            )? {
                refresh_operational_fields(
                    canonical,
                    stats.access_count,
                    Some(stats.last_accessed_at_ms),
                );
                self.upsert_record_unlocked(canonical).await?;
            }
            self.rewire_duplicate_edges(canonical_node_id, duplicate_node_id)?;
            self.add_supersedes_edge(canonical_node_id, duplicate_node_id, None)?;
            duplicate.status = MemoryStatus::Merged;
            duplicate.last_seen_at_ts = chrono::Utc::now().timestamp_millis();
            self.upsert_record_unlocked(&duplicate).await?;
        }
        Ok(())
    }

    fn rewire_duplicate_edges(&self, canonical: Ulid, duplicate: Ulid) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut edges = self.db().neighbours_out(duplicate, None)?;
        edges.extend(self.db().neighbours_in(duplicate, None)?);
        for mut edge in edges.into_iter().filter(|edge| edge.is_valid_at(now)) {
            if edge.src == duplicate {
                edge.src = canonical;
            }
            if edge.dst == duplicate {
                edge.dst = canonical;
            }
            if edge.src == edge.dst {
                continue;
            }
            for evidence in &mut edge.evidence {
                if *evidence == duplicate {
                    *evidence = canonical;
                }
            }
            edge.evidence.sort_unstable();
            edge.evidence.dedup();

            if let Some(mut existing) = self
                .db()
                .neighbours_out(edge.src, Some(&edge.label))?
                .into_iter()
                .find(|candidate| candidate.dst == edge.dst)
            {
                let previous = existing.clone();
                existing.weight = existing.weight.max(edge.weight);
                existing.created_at_ms = existing.created_at_ms.min(edge.created_at_ms);
                existing.valid_from_ms = match (existing.valid_from_ms, edge.valid_from_ms) {
                    (Some(left), Some(right)) => Some(left.min(right)),
                    (left, right) => left.or(right),
                };
                existing.valid_to_ms = match (existing.valid_to_ms, edge.valid_to_ms) {
                    (None, _) | (_, None) => None,
                    (Some(left), Some(right)) => Some(left.max(right)),
                };
                existing.evidence.extend(edge.evidence);
                existing.evidence.sort_unstable();
                existing.evidence.dedup();
                for (key, value) in edge.metadata {
                    existing.metadata.entry(key).or_insert(value);
                }
                if existing.src == previous.src
                    && existing.dst == previous.dst
                    && existing.label == previous.label
                    && existing.weight == previous.weight
                    && existing.created_at_ms == previous.created_at_ms
                    && existing.metadata == previous.metadata
                    && existing.valid_from_ms == previous.valid_from_ms
                    && existing.valid_to_ms == previous.valid_to_ms
                    && existing.evidence == previous.evidence
                {
                    continue;
                }
                edge = existing;
            }
            self.db().add_edge(edge)?;
        }
        Ok(())
    }

    async fn supersede_competing_records(
        &self,
        current: &MemoryRecord,
        origin_event_id: Option<&str>,
        now: i64,
        session_id: &str,
    ) -> anyhow::Result<SupersessionResolution> {
        let Some(memory_key) = current.memory_key.as_deref() else {
            return Ok(SupersessionResolution {
                winner: current.clone(),
                superseded_ids: Vec::new(),
            });
        };
        let mut active = self.find_active_by_memory_key(memory_key).await?;
        if !active
            .iter()
            .any(|record| record.memory_id == current.memory_id)
        {
            active.push(current.clone());
        }
        let mut ranked = active
            .into_iter()
            .map(|record| {
                let order = self.record_observation(&record)?;
                Ok((order, record.memory_id.clone(), record))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        ranked.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
        let Some((winner_order, _, mut winner)) = ranked.pop() else {
            return Ok(SupersessionResolution {
                winner: current.clone(),
                superseded_ids: Vec::new(),
            });
        };
        winner.memory_key = Some(memory_key.to_string());
        winner.content_fingerprint = Some(content_fingerprint(&winner.content));
        self.upsert_record_unlocked(&winner).await?;

        let winner_node_id = memory_node_id(&winner.memory_id);
        let mut superseded_ids = Vec::new();
        for (_, _, mut old) in ranked {
            if old.memory_id == winner.memory_id {
                continue;
            }
            let old_node_id = memory_node_id(&old.memory_id);
            let winner_evidence = winner.origin_event_id.as_deref().or(origin_event_id);
            self.add_supersedes_edge(winner_node_id, old_node_id, winner_evidence)?;

            // A derived claim is only meaningful while its source claim is
            // current. Invalidate descendants before the source so a retry can
            // still discover and finish an interrupted reconciliation.
            let derived = self.derived_closure(old_node_id, now)?;
            for derived_id in derived.into_iter().filter(|id| *id != old_node_id) {
                let Some(node) = self.db().get(derived_id)? else {
                    continue;
                };
                if node.state == MemoryState::Active {
                    self.db().retract(
                        derived_id,
                        Some(node.revision),
                        "derived_from_superseded_memory",
                        MemoryOperationContext {
                            actor: Some("miumiu-writeback".to_string()),
                            session_id: Some(session_id.to_string()),
                            request_id: origin_event_id.map(str::to_string),
                            reason: Some("correction_cascade".to_string()),
                        }
                        .audit(),
                    )?;
                }
            }
            old.status = MemoryStatus::Superseded;
            old.memory_key = Some(memory_key.to_string());
            old.content_fingerprint = Some(content_fingerprint(&old.content));
            old.last_seen_at_ts = old.last_seen_at_ts.max(winner_order.at_ms);
            self.upsert_record_unlocked(&old).await?;
            superseded_ids.push(old.memory_id);
        }
        superseded_ids.sort();
        superseded_ids.dedup();
        Ok(SupersessionResolution {
            winner,
            superseded_ids,
        })
    }

    fn observation_for_event(
        &self,
        event_id: Option<&str>,
        fallback_at_ms: i64,
    ) -> anyhow::Result<ObservationOrder> {
        let Some(event_id) = event_id else {
            return Ok(ObservationOrder {
                at_ms: fallback_at_ms,
                event_id: String::new(),
            });
        };
        let at_ms = match event_id.parse::<Ulid>() {
            Ok(id) => self
                .db()
                .get(id)?
                .map_or(fallback_at_ms, |node| node.created_at_ms),
            Err(_) => fallback_at_ms,
        };
        Ok(ObservationOrder {
            at_ms,
            event_id: event_id.to_string(),
        })
    }

    fn record_observation(&self, record: &MemoryRecord) -> anyhow::Result<ObservationOrder> {
        let mut event_ids = record.evidence_event_ids.clone();
        if let Some(origin) = &record.origin_event_id {
            event_ids.push(origin.clone());
        }
        event_ids.sort();
        event_ids.dedup();

        let mut latest = None;
        for event_id in event_ids {
            let Ok(id) = event_id.parse::<Ulid>() else {
                continue;
            };
            let Some(node) = self.db().get(id)? else {
                continue;
            };
            let observation = ObservationOrder {
                at_ms: node.created_at_ms,
                event_id,
            };
            if latest.as_ref().is_none_or(|current| observation > *current) {
                latest = Some(observation);
            }
        }
        Ok(latest.unwrap_or_else(|| ObservationOrder {
            at_ms: record.last_seen_at_ts,
            event_id: record.origin_event_id.clone().unwrap_or_default(),
        }))
    }

    fn add_supersedes_edge(
        &self,
        current: Ulid,
        old: Ulid,
        origin_event_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        self.db().add_edge(Edge {
            src: current,
            dst: old,
            label: "supersedes".to_string(),
            weight: 1.0,
            created_at_ms: now,
            metadata: BTreeMap::new(),
            revision: 1,
            valid_from_ms: Some(now),
            valid_to_ms: None,
            evidence: origin_event_id
                .and_then(|id| id.parse::<Ulid>().ok())
                .into_iter()
                .collect(),
        })?;
        Ok(())
    }

    /// Remove a memory and every currently-active derived memory from present
    /// recall. This is an audited, reversible retraction, not a secure erase;
    /// historical audit and as-of evidence remain available.
    pub async fn forget_memory(
        &self,
        id_or_prefix: &str,
        context: &MemoryOperationContext,
    ) -> anyhow::Result<ForgetOutcome> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let root = self.resolve_memory_node(id_or_prefix)?;
        let now = chrono::Utc::now().timestamp_millis();
        let affected = self.derived_closure(root.id, now)?;
        let mut affected_ids = Vec::new();
        let mut already_inactive_ids = Vec::new();

        for id in affected {
            let Some(node) = self.db().get(id)? else {
                continue;
            };
            if node.state != MemoryState::Active {
                already_inactive_ids.push(external_memory_id(&node));
                continue;
            }
            let reason = if id == root.id {
                context.reason.as_deref().unwrap_or("user_forget")
            } else {
                "derived_from_forgotten_memory"
            };
            self.db()
                .retract(id, Some(node.revision), reason, context.audit())?;
            affected_ids.push(external_memory_id(&node));
        }

        self.record_audit(
            context.session_id.as_deref().unwrap_or("system"),
            context.request_id.as_deref(),
            "memory_forgotten",
            Some(id_or_prefix),
            Some(json!({
                "affected_ids": affected_ids,
                "already_inactive_ids": already_inactive_ids,
                "at_ms": now,
            })),
        )
        .await;
        Ok(ForgetOutcome {
            requested_id: id_or_prefix.to_string(),
            affected_ids,
            already_inactive_ids,
        })
    }

    /// Apply the explicit MiuMiu retention policy. Episodes are intentionally
    /// never auto-retracted because they are provenance; long/identity memories
    /// are protected, and all eviction is soft retraction.
    pub async fn apply_retention(
        &self,
        now_ms: i64,
        policy: &RetentionPolicy,
        context: &MemoryOperationContext,
    ) -> anyhow::Result<RetentionReport> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let mut report = RetentionReport::default();
        let active = self
            .db()
            .scan_by_time(0, i64::MAX, usize::MAX)?
            .into_iter()
            .filter(|node| {
                node.state == MemoryState::Active
                    && matches!(node.kind, NodeKind::Fact | NodeKind::Entity)
            })
            .collect::<Vec<_>>();

        let mut eviction = Vec::<EvictionCandidate>::new();
        for node in &active {
            let stats = self.db().access_stats(node.id)?;
            let access_count = stats.as_ref().map_or(0, |stats| stats.access_count);
            let last_accessed_at_ms = stats.map(|stats| stats.last_accessed_at_ms);
            if let Some(mut record) = legacy_record(node) {
                let previous_tier = record.tier;
                let previous_reuse = record.reuse_count;
                let previous_used = record.last_used_at_ts;
                refresh_operational_fields(&mut record, access_count, last_accessed_at_ms);
                if record.tier != previous_tier
                    || record.reuse_count != previous_reuse
                    || record.last_used_at_ts != previous_used
                {
                    self.upsert_record_unlocked(&record).await?;
                    if record.tier != previous_tier {
                        report.promoted_ids.push(record.memory_id.clone());
                    }
                }
                let protected = record.tier == MemoryTier::Long
                    || record.core_identity_score >= 0.9
                    || record.importance_score >= 0.95;
                let last_signal = record
                    .last_used_at_ts
                    .unwrap_or(record.last_seen_at_ts)
                    .max(record.last_seen_at_ts);
                let ttl = match record.tier {
                    MemoryTier::Short => policy.short_ttl_ms,
                    MemoryTier::Middle => policy.middle_ttl_ms,
                    MemoryTier::Long => i64::MAX,
                };
                eviction.push(EvictionCandidate {
                    node_id: node.id,
                    priority: tier_priority(record.tier),
                    last_signal,
                    expired: !protected && now_ms.saturating_sub(last_signal) >= ttl,
                    protected,
                });
            } else {
                let dreamed = node.metadata.contains_key("dream_run_id");
                let last_signal = last_accessed_at_ms
                    .unwrap_or(node.updated_at_ms)
                    .max(node.updated_at_ms);
                eviction.push(EvictionCandidate {
                    node_id: node.id,
                    priority: if dreamed { 1 } else { 2 },
                    last_signal,
                    expired: dreamed && now_ms.saturating_sub(last_signal) >= policy.dreamed_ttl_ms,
                    protected: !dreamed,
                });
            }
        }

        let active_ids = active.iter().map(|node| node.id).collect::<BTreeSet<_>>();
        let mut selected_with_derivatives = BTreeSet::new();
        for candidate in eviction.iter().filter(|candidate| candidate.expired) {
            selected_with_derivatives.extend(self.derived_closure(candidate.node_id, now_ms)?);
        }

        let selected_active_count = selected_with_derivatives
            .iter()
            .filter(|node_id| active_ids.contains(node_id))
            .count();
        let active_after_expiry = active.len().saturating_sub(selected_active_count);
        let mut overflow = active_after_expiry.saturating_sub(policy.max_active_semantic_nodes);
        eviction.sort_by(|left, right| {
            left.protected
                .cmp(&right.protected)
                .then_with(|| left.priority.cmp(&right.priority))
                .then_with(|| left.last_signal.cmp(&right.last_signal))
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        for candidate in &eviction {
            if overflow == 0 {
                break;
            }
            if candidate.protected || selected_with_derivatives.contains(&candidate.node_id) {
                continue;
            }
            let closure = self.derived_closure(candidate.node_id, now_ms)?;
            let newly_selected = closure
                .iter()
                .filter(|node_id| {
                    active_ids.contains(node_id) && !selected_with_derivatives.contains(node_id)
                })
                .count();
            selected_with_derivatives.extend(closure);
            overflow = overflow.saturating_sub(newly_selected);
        }
        report.protected_overflow = overflow;

        for node_id in selected_with_derivatives {
            let Some(node) = self.db().get(node_id)? else {
                continue;
            };
            if node.state != MemoryState::Active {
                continue;
            }
            self.db().retract(
                node_id,
                Some(node.revision),
                "miumiu_retention",
                context.audit(),
            )?;
            report.retracted_ids.push(external_memory_id(&node));
        }
        report.promoted_ids.sort();
        report.promoted_ids.dedup();
        report.retracted_ids.sort();
        report.retracted_ids.dedup();
        Ok(report)
    }

    /// Run mmdb's native consolidation while holding the same lifecycle lock
    /// used by recall, correction, forgetting, and retention.
    pub async fn maintain(
        &self,
        trigger: MaintenanceTrigger,
        context: AuditContext,
    ) -> anyhow::Result<Option<DreamRun>> {
        let _guard = self.semantic_mutation_lock.lock().await;
        self.db()
            .maintain(trigger, context)
            .await
            .map_err(Into::into)
    }

    /// Explicitly backfill active semantic nodes for embedding profiles owned
    /// by `client_id`. Profile changes remain cheap for ordinary startup/search;
    /// operators opt into potentially costly network projection via maintenance.
    pub async fn backfill_embedding_client(
        &self,
        client_id: &str,
    ) -> anyhow::Result<ProjectionBackfillReport> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let profiles = self
            .db()
            .memory_profile()?
            .embedding_profiles
            .into_iter()
            .filter(|profile| profile.client_id == client_id)
            .collect::<Vec<_>>();
        let mut report = ProjectionBackfillReport::default();
        if profiles.is_empty() {
            return Ok(report);
        }

        for node in self
            .db()
            .scan_by_time(0, i64::MAX, usize::MAX)?
            .into_iter()
            .filter(|node| {
                node.state == MemoryState::Active
                    && matches!(node.kind, NodeKind::Fact | NodeKind::Entity)
            })
        {
            let statuses = self.db().projection_statuses(node.id)?;
            for profile in &profiles {
                if statuses
                    .iter()
                    .any(|status| status.is_current_for(profile, &node))
                {
                    report.already_ready += 1;
                    continue;
                }
                match self.db().retry_projection(node.id, &profile.id).await {
                    Ok(status) if status.state == ProjectionState::Ready => report.projected += 1,
                    Ok(_) | Err(_) => report.failed += 1,
                }
            }
        }
        Ok(report)
    }

    async fn find_active_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let mut records = BTreeMap::new();
        for record in self
            .db()
            .nodes_by_metadata(META_CONTENT_FINGERPRINT, &json!(fingerprint))?
            .into_iter()
            .filter(|node| node.state == MemoryState::Active)
            .filter_map(|node| legacy_record(&node))
        {
            records.insert(record.memory_id.clone(), record);
        }
        for record in self
            .list_records(None, Some(MemoryStatus::Active))
            .await?
            .into_iter()
            .filter(|record| {
                record
                    .content_fingerprint
                    .as_deref()
                    .is_some_and(|stored| stored == fingerprint)
                    || content_fingerprint(&record.content) == fingerprint
            })
        {
            records.insert(record.memory_id.clone(), record);
        }
        let mut records = records.into_values().collect::<Vec<_>>();
        records.sort_by_key(|record| record.first_seen_at_ts);
        Ok(records)
    }

    async fn find_active_by_memory_key(
        &self,
        memory_key: &str,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let mut records = BTreeMap::new();
        for record in self
            .db()
            .nodes_by_metadata(META_MEMORY_KEY, &json!(memory_key))?
            .into_iter()
            .filter(|node| node.state == MemoryState::Active)
            .filter_map(|node| legacy_record(&node))
        {
            records.insert(record.memory_id.clone(), record);
        }
        for record in self
            .list_records(None, Some(MemoryStatus::Active))
            .await?
            .into_iter()
            .filter(|record| {
                record.memory_key.as_deref() == Some(memory_key)
                    || crate::memory::extractor::infer_memory_key(&record.content).as_deref()
                        == Some(memory_key)
            })
        {
            records.insert(record.memory_id.clone(), record);
        }
        let mut records = records.into_values().collect::<Vec<_>>();
        records.sort_by_key(|record| record.first_seen_at_ts);
        Ok(records)
    }

    fn resolve_memory_node(&self, id_or_prefix: &str) -> anyhow::Result<MemoryNode> {
        let id_or_prefix = id_or_prefix.trim();
        anyhow::ensure!(!id_or_prefix.is_empty(), "memory id is required");
        if let Ok(id) = id_or_prefix.parse::<Ulid>() {
            if let Some(node) = self.db().get(id)? {
                return Ok(node);
            }
        }
        let mapped = memory_node_id(id_or_prefix);
        if let Some(node) = self.db().get(mapped)? {
            if legacy_record(&node)
                .as_ref()
                .is_some_and(|record| record.memory_id == id_or_prefix)
            {
                return Ok(node);
            }
        }

        let matches = self
            .db()
            .scan_by_time(0, i64::MAX, usize::MAX)?
            .into_iter()
            .filter(|node| {
                node.id.to_string().starts_with(id_or_prefix)
                    || legacy_record(node)
                        .is_some_and(|record| record.memory_id.starts_with(id_or_prefix))
            })
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => anyhow::bail!("memory `{id_or_prefix}` was not found"),
            [node] => Ok(node.clone()),
            _ => anyhow::bail!("memory prefix `{id_or_prefix}` is ambiguous"),
        }
    }

    fn derived_closure(&self, root: Ulid, as_of_ms: i64) -> anyhow::Result<Vec<Ulid>> {
        let mut queue = VecDeque::from([root]);
        let mut seen = BTreeSet::new();
        while let Some(id) = queue.pop_front() {
            if !seen.insert(id) {
                continue;
            }
            for edge in self
                .db()
                .neighbours_in(id, Some("derived_from"))?
                .into_iter()
                .filter(|edge| edge.is_valid_at(as_of_ms))
            {
                queue.push_back(edge.src);
            }
        }
        Ok(seen.into_iter().collect())
    }
}

#[derive(Debug)]
struct EvictionCandidate {
    node_id: Ulid,
    priority: u8,
    last_signal: i64,
    expired: bool,
    protected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ObservationOrder {
    at_ms: i64,
    event_id: String,
}

#[derive(Debug)]
struct SupersessionResolution {
    winner: MemoryRecord,
    superseded_ids: Vec<String>,
}

fn recalled_memory(
    evidence: mmdb::RecallEvidence,
    stats: Option<&mmdb::AccessStats>,
) -> Option<RecalledMemory> {
    let content = node_text(&evidence.node)?;
    let record = legacy_record(&evidence.node);
    let access_count = stats.map_or(0, |stats| stats.access_count);
    let last_accessed_at_ms = stats.map(|stats| stats.last_accessed_at_ms);
    let (memory_id, summary, tier, source_type, stability_score, reuse_count, last_used_at_ts) =
        match record {
            Some(mut record) => {
                refresh_operational_fields(&mut record, access_count, last_accessed_at_ms);
                (
                    record.memory_id,
                    record.summary,
                    record.tier,
                    record.source_type,
                    record.stability_score,
                    record.reuse_count.max(0) as u64,
                    record.last_used_at_ts,
                )
            }
            None => {
                let tier = evidence
                    .node
                    .metadata
                    .get(META_TIER)
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(MemoryTier::Middle);
                (
                    evidence.node.id.to_string(),
                    evidence
                        .node
                        .metadata
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    tier,
                    if evidence.node.metadata.contains_key("dream_run_id") {
                        "dream".to_string()
                    } else {
                        "mmdb".to_string()
                    },
                    stability_from_signals(1, access_count, 0.0),
                    access_count,
                    last_accessed_at_ms,
                )
            }
        };
    let source = if evidence.node.metadata.contains_key("dream_run_id") {
        MemorySource::Dream
    } else if evidence.node.metadata.contains_key("miumiu_record") {
        MemorySource::Miumiu
    } else {
        MemorySource::Native
    };
    let vector_score = evidence
        .vectors
        .iter()
        .map(|vector| vector.similarity)
        .max_by(f32::total_cmp);
    Some(RecalledMemory {
        memory_id,
        node_id: evidence.node.id.to_string(),
        node_kind: node_kind_name(evidence.node.kind).to_string(),
        content,
        summary,
        tier,
        source_type,
        source,
        score: evidence.score,
        lexical_score: evidence.lexical_score,
        vector_score,
        provenance: evidence
            .provenance
            .into_iter()
            .map(|id| id.to_string())
            .collect(),
        conflicts: evidence
            .conflicts
            .into_iter()
            .map(|id| id.to_string())
            .collect(),
        verified: evidence.verified,
        reuse_count,
        last_used_at_ts,
        stability_score,
    })
}

pub fn canonical_content(text: &str) -> String {
    let mut normalized = String::new();
    let mut pending_space = false;
    for character in text.trim().chars().flat_map(char::to_lowercase) {
        if !is_fingerprint_separator(character) {
            if pending_space && !normalized.is_empty() {
                normalized.push(' ');
            }
            normalized.push(character);
            pending_space = false;
        } else {
            pending_space = true;
        }
    }
    normalized
}

fn is_fingerprint_separator(character: char) -> bool {
    character.is_whitespace()
        || matches!(
            character,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | '-'
                | '_'
                | '/'
                | '\\'
                | '\''
                | '"'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '|'
                | '~'
                | '。'
                | '，'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '·'
        )
}

pub fn content_fingerprint(text: &str) -> String {
    blake3::hash(canonical_content(text).as_bytes())
        .to_hex()
        .to_string()
}

fn normalize_memory_key(value: &str) -> Option<String> {
    let key = value.trim().to_lowercase();
    (!key.is_empty()).then(|| key.chars().take(128).collect())
}

fn legacy_record(node: &MemoryNode) -> Option<MemoryRecord> {
    let mut record: MemoryRecord =
        serde_json::from_value(node.metadata.get("miumiu_record")?.clone()).ok()?;
    record.status = match (node.state, record.status) {
        (MemoryState::Active | MemoryState::Pending, status) => status,
        (MemoryState::Superseded, MemoryStatus::Merged | MemoryStatus::Superseded) => record.status,
        (MemoryState::Superseded, _) => MemoryStatus::Superseded,
        (MemoryState::Retracted, _) => MemoryStatus::Pruned,
    };
    Some(record)
}

fn normalize_evidence_ids(record: &mut MemoryRecord) {
    if let Some(origin) = record.origin_event_id.as_ref() {
        record.evidence_event_ids.push(origin.clone());
    }
    record.evidence_event_ids.sort();
    record.evidence_event_ids.dedup();
}

fn external_memory_id(node: &MemoryNode) -> String {
    legacy_record(node)
        .map(|record| record.memory_id)
        .unwrap_or_else(|| node.id.to_string())
}

fn node_text(node: &MemoryNode) -> Option<String> {
    match &node.content {
        Content::Text(text) => Some(text.clone()),
        Content::Structured(value) => serde_json::to_string(value).ok(),
        Content::Blob { .. } => None,
    }
}

fn merge_scores(record: &mut MemoryRecord, scores: &JudgeScores) {
    let prior = record.mention_count.saturating_sub(1).max(1) as f64;
    let total = prior + 1.0;
    record.importance_score = ((record.importance_score * prior) + scores.importance_score) / total;
    record.core_identity_score =
        ((record.core_identity_score * prior) + scores.core_identity_score) / total;
    record.confidence = 1.0 - ((1.0 - record.confidence) * (1.0 - scores.confidence));
    record.contradiction_risk = record
        .contradiction_risk
        .min(scores.contradiction_risk)
        .clamp(0.0, 1.0);
}

fn refresh_operational_fields(
    record: &mut MemoryRecord,
    access_count: u64,
    last_accessed_at_ms: Option<i64>,
) {
    record.reuse_count = record
        .reuse_count
        .max(access_count.min(i64::MAX as u64) as i64);
    record.last_used_at_ts = match (record.last_used_at_ts, last_accessed_at_ms) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    };
    let next = operational_tier(record);
    if tier_priority(next) > tier_priority(record.tier) {
        record.tier = next;
    }
    record.stability_score = stability_from_signals(
        record.mention_count,
        record.reuse_count.max(0) as u64,
        record.contradiction_risk,
    );
}

fn operational_tier(record: &MemoryRecord) -> MemoryTier {
    let signal = record.mention_count.max(0) as u64 + record.reuse_count.max(0) as u64;
    if record.core_identity_score >= 0.9 && signal >= 3 {
        MemoryTier::Long
    } else if record.importance_score >= 0.85 || signal >= 2 {
        MemoryTier::Middle
    } else {
        MemoryTier::Short
    }
}

fn stability_from_signals(mention_count: i64, reuse_count: u64, contradiction: f64) -> f64 {
    let positive =
        0.35 + mention_count.clamp(0, 5) as f64 * 0.08 + reuse_count.min(5) as f64 * 0.07;
    (positive * (1.0 - contradiction.clamp(0.0, 1.0) * 0.5)).clamp(0.0, 1.0)
}

fn tier_priority(tier: MemoryTier) -> u8 {
    match tier {
        MemoryTier::Short => 0,
        MemoryTier::Middle => 1,
        MemoryTier::Long => 2,
    }
}

fn node_kind_name(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Episode => "episode",
        NodeKind::Fact => "fact",
        NodeKind::Entity => "entity",
        NodeKind::Artifact => "artifact",
    }
}

fn recall_status(status: &RecallStatus) -> String {
    match status {
        RecallStatus::Deterministic => "deterministic".to_string(),
        RecallStatus::Adjudicated => "adjudicated".to_string(),
        RecallStatus::Degraded { reason } => format!("degraded: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::types::MemoryKind;

    #[test]
    fn canonical_content_is_unicode_aware() {
        assert_eq!(
            canonical_content("  我最喜欢：乌龙茶！ "),
            "我最喜欢 乌龙茶"
        );
        assert_eq!(canonical_content("Dark--MODE"), "dark mode");
        assert_ne!(
            content_fingerprint("I use C++"),
            content_fingerprint("I use C#")
        );
        assert_ne!(
            content_fingerprint("My favorite emoji is 🐈"),
            content_fingerprint("My favorite emoji is 🐕")
        );
    }

    #[test]
    fn operational_tiers_require_real_signals() {
        let mut record = MemoryRecord {
            memory_id: "x".to_string(),
            kind: MemoryKind::User,
            content: "fact".to_string(),
            summary: None,
            memory_key: None,
            content_fingerprint: None,
            evidence_event_ids: Vec::new(),
            merged_memory_ids: Vec::new(),
            tier: MemoryTier::Short,
            status: MemoryStatus::Active,
            source_type: "test".to_string(),
            importance_score: 0.5,
            core_identity_score: 0.2,
            mention_count: 1,
            reuse_count: 0,
            confidence: 0.8,
            stability_score: 0.0,
            contradiction_risk: 0.0,
            first_seen_at_ts: 0,
            last_seen_at_ts: 0,
            last_used_at_ts: None,
            origin_event_id: None,
        };
        assert_eq!(operational_tier(&record), MemoryTier::Short);
        record.reuse_count = 1;
        assert_eq!(operational_tier(&record), MemoryTier::Middle);
        record.core_identity_score = 0.95;
        record.mention_count = 2;
        assert_eq!(operational_tier(&record), MemoryTier::Long);
    }
}
