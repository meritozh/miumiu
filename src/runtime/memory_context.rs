use crate::memory::embeddings::EmbeddingService;
use crate::memory::store::MemoryStore;
use crate::memory::types::MemoryRecord;
use std::collections::HashSet;

const MAX_ENTRIES: usize = 5;
const MAX_CONTENT_LEN: usize = 200;

fn summarize(record: &MemoryRecord) -> String {
    let text = record.summary.as_deref().unwrap_or(&record.content);
    if text.len() <= MAX_CONTENT_LEN {
        text.to_string()
    } else {
        format!("{}…", &text[..MAX_CONTENT_LEN - 1])
    }
}

/// Build a memory context prefix using hybrid FTS + vector search.
pub async fn build_memory_prefix(
    store: &MemoryStore,
    query: &str,
    embedding_service: Option<&EmbeddingService>,
) -> String {
    let mut records: Vec<MemoryRecord> =
        match crate::memory::retriever::retrieve_memories(store, query, Some(MAX_ENTRIES), None)
            .await
        {
            Ok(r) => r,
            Err(_) => return String::new(),
        };

    // If embeddings are available, also do vector search and merge results.
    if let Some(es) = embedding_service {
        if es.is_enabled() {
            if let Ok(matches) = es.search_default(query).await {
                let seen: HashSet<String> = records.iter().map(|r| r.memory_id.clone()).collect();
                for m in matches {
                    if seen.contains(&m.memory_id) {
                        continue;
                    }
                    if let Ok(Some(rec)) = store.get_record(&m.memory_id).await {
                        records.push(rec);
                    }
                }
            }
        }
    }

    records.truncate(MAX_ENTRIES * 2);
    if records.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = records
        .iter()
        .map(|r| format!("- {}", summarize(r)))
        .collect();
    format!(
        "Relevant things you know about the user:\n{}",
        lines.join("\n")
    )
}
