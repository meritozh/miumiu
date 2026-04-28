use crate::memory::extractor;
use crate::memory::store::MemoryStore;

pub async fn run_writeback(
    store: &MemoryStore,
    user_text: &str,
    _session_id: &str,
) -> anyhow::Result<()> {
    let candidates = extractor::fallback_extract(user_text);
    for candidate in candidates {
        let record = crate::memory::types::MemoryRecord {
            memory_id: uuid::Uuid::new_v4().to_string(),
            kind: candidate.kind,
            content: candidate.content,
            summary: candidate.summary,
            tier: crate::memory::types::MemoryTier::Short,
            status: crate::memory::types::MemoryStatus::Active,
            source_type: candidate.source_type,
            importance_score: 0.5,
            core_identity_score: 0.3,
            mention_count: 1,
            reuse_count: 0,
            confidence: 0.8,
            stability_score: 0.5,
            contradiction_risk: 0.0,
            first_seen_at_ts: chrono::Utc::now().timestamp_millis(),
            last_seen_at_ts: chrono::Utc::now().timestamp_millis(),
            last_used_at_ts: None,
            origin_event_id: None,
        };
        if let Err(e) = store.upsert_record(&record).await {
            tracing::warn!("memory writeback failed for {}: {e}", record.memory_id);
        }
    }
    Ok(())
}
