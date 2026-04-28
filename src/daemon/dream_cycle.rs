use crate::memory::dream::{self, DreamStore};
use crate::memory::paths::RuntimePaths;
use crate::memory::store::MemoryStore;
use crate::memory::types::{MemoryRecord, MemoryStatus};

struct DreamStoreAdapter {
    records: Vec<MemoryRecord>,
    upserts: Vec<MemoryRecord>,
    status_updates: Vec<(String, MemoryStatus)>,
}

impl DreamStoreAdapter {
    fn new(records: Vec<MemoryRecord>) -> Self {
        Self {
            records,
            upserts: Vec::new(),
            status_updates: Vec::new(),
        }
    }
}

impl DreamStore for DreamStoreAdapter {
    fn upsert_record(&mut self, record: &MemoryRecord) {
        self.upserts.push(record.clone());
    }

    fn get_record(&self, memory_id: &str) -> Option<MemoryRecord> {
        self.records
            .iter()
            .find(|r| r.memory_id == memory_id)
            .cloned()
    }

    fn update_status(&mut self, memory_id: &str, status: MemoryStatus) {
        self.status_updates
            .push((memory_id.to_string(), status));
    }
}

pub struct DreamCycleResult {
    pub run_id: String,
    pub selected: usize,
    pub merged: usize,
    pub promoted: usize,
    pub demoted: usize,
    pub pruned: usize,
    pub conflicted: usize,
    pub duration_ms: u64,
}

pub async fn run_dream_cycle(
    store: &MemoryStore,
    _paths: &RuntimePaths,
    now_ts: i64,
) -> anyhow::Result<DreamCycleResult> {
    let start = std::time::Instant::now();
    let run_id = uuid::Uuid::new_v4().to_string();

    let candidates = super::candidate_selector::select_candidates(
        store, now_ts, 300_000,
    ).await;

    let selected = candidates.len();
    if selected == 0 {
        return Ok(DreamCycleResult {
            run_id,
            selected: 0,
            merged: 0,
            promoted: 0,
            demoted: 0,
            pruned: 0,
            conflicted: 0,
            duration_ms: start.elapsed().as_millis() as u64,
        });
    }

    let records: Vec<MemoryRecord> = {
        let mut recs = Vec::new();
        for id in &candidates {
            if let Ok(Some(r)) = store.get_record(id).await {
                recs.push(r);
            }
        }
        recs
    };

    let mut adapter = DreamStoreAdapter::new(records);
    let result = dream::run_dream_batch(&mut adapter, &candidates);

    for record in &adapter.upserts {
        if let Err(e) = store.upsert_record(record).await {
            tracing::warn!("dream upsert failed for {}: {e}", record.memory_id);
        }
    }
    for (memory_id, status) in &adapter.status_updates {
        if let Err(e) = store.update_status(memory_id, *status).await {
            tracing::warn!("dream status update failed for {memory_id}: {e}");
        }
    }

    Ok(DreamCycleResult {
        run_id,
        selected,
        merged: result.merged_count,
        promoted: 0,
        demoted: 0,
        pruned: 0,
        conflicted: 0,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}
