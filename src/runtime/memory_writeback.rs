use crate::llm::router::LlmRouter;
use crate::memory::embeddings::EmbeddingService;
use crate::memory::extractor;
use crate::memory::judge;
use crate::memory::store::MemoryStore;
use std::sync::Arc;

/// Run memory writeback: extract notable facts from the user's turn, score them
/// with the LLM judge, and persist them to the memory store.
///
/// When `router` is provided, uses LLM-backed extraction and scoring. Falls
/// back to heuristic extraction when no router is available or the LLM call
/// fails.
pub async fn run_writeback(
    store: &MemoryStore,
    user_text: &str,
    session_id: &str,
    embedding_service: Option<&EmbeddingService>,
    router: Option<&Arc<LlmRouter>>,
) -> anyhow::Result<()> {
    // Extract memory candidates.
    let extract = extractor::create_llm_extractor(router.cloned());
    let candidates = extract(user_text.to_string()).await;

    // Create a judge for scoring.
    let score = judge::create_llm_judge(router.cloned());

    for candidate in candidates {
        // Skip empty or trivial content.
        let content = candidate.content.trim();
        if content.is_empty() || content.len() < 3 {
            continue;
        }

        // Score the candidate using the LLM judge (or heuristic fallback).
        let scores = score(content.to_string()).await;

        let record = crate::memory::types::MemoryRecord {
            memory_id: uuid::Uuid::new_v4().to_string(),
            kind: candidate.kind,
            content: content.to_string(),
            summary: candidate.summary.clone(),
            tier: crate::memory::types::MemoryTier::Short,
            status: crate::memory::types::MemoryStatus::Active,
            source_type: candidate.source_type.clone(),
            importance_score: scores.importance_score,
            core_identity_score: scores.core_identity_score,
            mention_count: 1,
            reuse_count: 0,
            confidence: scores.confidence,
            stability_score: 0.5,
            contradiction_risk: scores.contradiction_risk,
            first_seen_at_ts: chrono::Utc::now().timestamp_millis(),
            last_seen_at_ts: chrono::Utc::now().timestamp_millis(),
            last_used_at_ts: None,
            origin_event_id: None,
        };

        // Check if this is a create or update by looking for an existing record.
        let existing = store.get_record(&record.memory_id).await?;
        let is_update = existing.is_some();

        if let Err(e) = store.upsert_record(&record).await {
            tracing::warn!("memory writeback failed for {}: {e}", record.memory_id);
        } else {
            // Record the memory creation/update in the audit table.
            let action = if is_update {
                "memory_updated"
            } else {
                "memory_created"
            };
            store
                .insert_audit_entry(
                    action,
                    Some(&record.memory_id),
                    Some(serde_json::json!({
                        "kind": record.kind.to_string(),
                        "tier": record.tier.to_string(),
                        "importance": record.importance_score,
                        "session_id": session_id,
                    })),
                    "writeback",
                )
                .await;
        }
        if let Some(es) = embedding_service {
            if let Err(e) = es.upsert_embedding(&record).await {
                tracing::warn!("embedding upsert failed for {}: {e}", record.memory_id);
            }
        }
    }
    Ok(())
}
