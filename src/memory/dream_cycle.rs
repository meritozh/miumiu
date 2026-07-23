//! Dream cycle orchestrator: periodically consolidates, merges, and evolves
//! memory records.
//!
//! The dream cycle runs in the background (triggered by a timer or manually)
//! and performs three operations:
//! 1. **Merge** — detect and merge duplicate/similar memories
//! 2. **Evolve** — promote/demote/prune memories based on usage signals
//! 3. **Record** — log the dream run for audit/debugging

use crate::memory::dream::{run_dream_batch, DreamBatchResult};
use crate::memory::evolution::{
    compute_evolution_signals, decide_dream_action, decide_tier_action, DreamInput,
    EvolutionSignalInput, TierInput,
};
use crate::memory::store::MemoryStore;
use crate::memory::types::{
    EvolutionAction, EvolutionActionType, MemoryRecord, MemoryStatus, MemoryTier,
};
use std::collections::HashMap;

/// How many candidate memories to process per dream cycle.
const DEFAULT_BATCH_SIZE: usize = 50;

/// Result of one full dream cycle.
#[derive(Debug, Clone)]
pub struct DreamCycleResult {
    pub merged: usize,
    pub promoted: usize,
    pub downgraded: usize,
    pub pruned: usize,
    pub tier_changes: usize,
    pub processed: usize,
}

/// Run one full dream cycle: select candidates, merge duplicates, and apply
/// evolution decisions.
pub async fn run_dream_cycle(
    store: &MemoryStore,
    batch_size: Option<usize>,
) -> anyhow::Result<DreamCycleResult> {
    let batch_size = batch_size.unwrap_or(DEFAULT_BATCH_SIZE);

    // Start a dream run record.
    let dream_run_id = uuid::Uuid::new_v4().to_string();
    let started_at_ts = chrono::Utc::now().timestamp_millis();
    store.create_dream_run(&dream_run_id, started_at_ts).await?;

    // Select candidate memories: Short and Middle tier, active status.
    // Fetch both tiers separately since list_records takes one tier at a time.
    let mut candidates = store
        .list_records(Some(MemoryTier::Short), Some(MemoryStatus::Active))
        .await?;
    let middle = store
        .list_records(Some(MemoryTier::Middle), Some(MemoryStatus::Active))
        .await?;
    candidates.extend(middle);
    candidates.truncate(batch_size);

    if candidates.is_empty() {
        store
            .complete_dream_run(crate::memory::types::CompleteDreamRunInput {
                run_id: dream_run_id,
                status: crate::memory::types::DreamRunStatus::Completed,
                completed_at_ts: chrono::Utc::now().timestamp_millis(),
                batch_size: batch_size as i64,
            })
            .await?;
        return Ok(DreamCycleResult {
            merged: 0,
            promoted: 0,
            downgraded: 0,
            pruned: 0,
            tier_changes: 0,
            processed: 0,
        });
    }

    let candidate_ids: Vec<String> = candidates.iter().map(|r| r.memory_id.clone()).collect();

    // Phase 1: Merge duplicates using an in-memory dream store.
    let mut dream_store: HashMap<String, MemoryRecord> = candidates
        .iter()
        .map(|r| (r.memory_id.clone(), r.clone()))
        .collect();

    let merge_result: DreamBatchResult = run_dream_batch(&mut dream_store, &candidate_ids);

    // Persist merged records back to the real store.
    for record in dream_store.values() {
        store.upsert_record(record).await?;
    }

    // Audit: log every memory that was merged (marked as Merged status).
    for merged_id in &merge_result.merged_ids {
        store
            .insert_audit_entry(
                "memory_merged",
                Some(merged_id),
                Some(serde_json::json!({
                    "dream_run_id": dream_run_id,
                })),
                "dream_cycle",
            )
            .await;
    }

    // Phase 2: Apply evolution decisions to the processed memories.
    let now_ts = chrono::Utc::now().timestamp_millis();
    let mut promoted = 0usize;
    let mut downgraded = 0usize;
    let mut pruned = 0usize;
    let mut tier_changes = 0usize;

    for memory_id in &merge_result.processed_ids {
        let Some(record) = store.get_record(memory_id).await? else {
            continue;
        };

        if record.status != MemoryStatus::Active {
            continue;
        }

        // Compute evolution signals.
        let signals = compute_evolution_signals(&EvolutionSignalInput {
            mention_count: record.mention_count as f64,
            reuse_count: record.reuse_count as f64,
            corrected_count: 0.0, // tracked via audit log, simplified
            contradiction_count: record.contradiction_risk,
            last_used_at_ts: record.last_used_at_ts,
            now_ts,
        });

        // Decide dream action.
        let is_identity = record.core_identity_score >= 0.9;
        let decision = decide_dream_action(&DreamInput {
            is_identity_critical: is_identity,
            mention_strength: signals.mention_strength,
            reuse_strength: signals.reuse_strength,
            staleness: signals.staleness,
            contradiction_pressure: signals.contradiction_pressure,
        });

        match decision.action_type {
            EvolutionActionType::MemoryPromoted => {
                let tier_decision = decide_tier_action(&TierInput {
                    importance_score: record.importance_score,
                    core_identity_score: record.core_identity_score,
                    mention_count: record.mention_count,
                    reuse_count: record.reuse_count,
                    contradiction_risk: record.contradiction_risk,
                });

                let new_tier = match tier_decision {
                    crate::memory::evolution::TierAction::PromoteToLong => MemoryTier::Long,
                    crate::memory::evolution::TierAction::PromoteToMiddle => MemoryTier::Middle,
                    _ => continue,
                };

                if new_tier != record.tier {
                    store.update_tier(memory_id, new_tier).await?;
                    tier_changes += 1;
                }
                promoted += 1;

                store
                    .insert_audit_entry(
                        "memory_promoted",
                        Some(memory_id),
                        Some(serde_json::json!({
                            "reason": decision.reason,
                            "new_tier": format!("{}", new_tier),
                            "dream_run_id": dream_run_id,
                        })),
                        "dream_cycle",
                    )
                    .await;

                store
                    .record_evolution_action(&EvolutionAction {
                        action_id: uuid::Uuid::new_v4().to_string(),
                        action_type: EvolutionActionType::MemoryPromoted,
                        memory_id: Some(memory_id.clone()),
                        session_id: None,
                        detail_json: serde_json::json!({
                            "reason": decision.reason,
                            "new_tier": format!("{}", new_tier),
                        })
                        .to_string(),
                        created_at_ts: now_ts,
                    })
                    .await?;
            }
            EvolutionActionType::MemoryDowngraded => {
                if record.tier != MemoryTier::Short {
                    store.update_tier(memory_id, MemoryTier::Short).await?;
                    tier_changes += 1;
                }
                downgraded += 1;

                store
                    .insert_audit_entry(
                        "memory_downgraded",
                        Some(memory_id),
                        Some(serde_json::json!({
                            "reason": decision.reason,
                            "dream_run_id": dream_run_id,
                        })),
                        "dream_cycle",
                    )
                    .await;

                store
                    .record_evolution_action(&EvolutionAction {
                        action_id: uuid::Uuid::new_v4().to_string(),
                        action_type: EvolutionActionType::MemoryDowngraded,
                        memory_id: Some(memory_id.clone()),
                        session_id: None,
                        detail_json: serde_json::json!({ "reason": decision.reason }).to_string(),
                        created_at_ts: now_ts,
                    })
                    .await?;
            }
            EvolutionActionType::MemoryPruned => {
                store
                    .update_status(memory_id, MemoryStatus::Superseded)
                    .await?;
                pruned += 1;

                store
                    .record_evolution_action(&EvolutionAction {
                        action_id: uuid::Uuid::new_v4().to_string(),
                        action_type: EvolutionActionType::MemoryPruned,
                        memory_id: Some(memory_id.clone()),
                        session_id: None,
                        detail_json: serde_json::json!({ "reason": decision.reason }).to_string(),
                        created_at_ts: now_ts,
                    })
                    .await?;
            }
            _ => {}
        }
    }

    // Mark the dream run as complete.
    store
        .complete_dream_run(crate::memory::types::CompleteDreamRunInput {
            run_id: dream_run_id,
            status: crate::memory::types::DreamRunStatus::Completed,
            completed_at_ts: chrono::Utc::now().timestamp_millis(),
            batch_size: batch_size as i64,
        })
        .await?;

    let result = DreamCycleResult {
        merged: merge_result.merged_count,
        promoted,
        downgraded,
        pruned,
        tier_changes,
        processed: merge_result.processed_ids.len(),
    };

    tracing::info!(
        "dream cycle complete: {} processed, {} merged, {} promoted, {} downgraded, {} pruned, {} tier changes",
        result.processed,
        result.merged,
        result.promoted,
        result.downgraded,
        result.pruned,
        result.tier_changes
    );

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::db::Database;
    use crate::memory::schema;
    use crate::memory::types::{MemoryKind, MemoryRecord};
    use std::sync::Arc;

    async fn setup() -> (tempfile::TempDir, MemoryStore) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        schema::init_schema(&db).await.unwrap();
        let store = MemoryStore::new(Arc::new(db));
        (tmp, store)
    }

    fn make_record(id: &str, content: &str, tier: MemoryTier) -> MemoryRecord {
        MemoryRecord {
            memory_id: id.to_string(),
            kind: MemoryKind::User,
            content: content.to_string(),
            summary: None,
            tier,
            status: MemoryStatus::Active,
            source_type: "conversation".to_string(),
            importance_score: 0.5,
            core_identity_score: 0.3,
            mention_count: 1,
            reuse_count: 0,
            confidence: 0.8,
            stability_score: 0.5,
            contradiction_risk: 0.0,
            first_seen_at_ts: 1000,
            last_seen_at_ts: 1000,
            last_used_at_ts: None,
            origin_event_id: None,
        }
    }

    #[tokio::test]
    async fn dream_cycle_merges_duplicates() {
        let (_tmp, store) = setup().await;

        // Insert two identical memories.
        let r1 = make_record("mem-1", "user prefers dark mode", MemoryTier::Short);
        let r2 = make_record("mem-2", "user prefers dark mode", MemoryTier::Short);
        store.upsert_record(&r1).await.unwrap();
        store.upsert_record(&r2).await.unwrap();

        let result = run_dream_cycle(&store, Some(50)).await.unwrap();
        assert_eq!(result.merged, 1);
        assert!(result.processed >= 2);
    }

    #[tokio::test]
    async fn dream_cycle_empty_store() {
        let (_tmp, store) = setup().await;
        let result = run_dream_cycle(&store, Some(50)).await.unwrap();
        assert_eq!(result.processed, 0);
        assert_eq!(result.merged, 0);
    }

    #[tokio::test]
    async fn dream_cycle_records_dream_run() {
        let (_tmp, store) = setup().await;
        let r1 = make_record("mem-1", "user likes rust", MemoryTier::Short);
        store.upsert_record(&r1).await.unwrap();

        let _result = run_dream_cycle(&store, Some(50)).await.unwrap();

        // Check that a dream run was recorded.
        let last = store.get_last_completed_dream_run_ts().await.unwrap();
        assert!(last.is_some());
    }
}
