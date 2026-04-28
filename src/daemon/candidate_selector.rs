use crate::memory::store::MemoryStore;

pub async fn select_candidates(
    store: &MemoryStore,
    now_ts: i64,
    staleness_threshold_ms: i64,
) -> Vec<String> {
    let records = match store.list_all_active().await {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    records
        .iter()
        .filter(|r| {
            let staleness = now_ts - r.last_seen_at_ts;
            staleness > staleness_threshold_ms
        })
        .map(|r| r.memory_id.clone())
        .collect()
}
