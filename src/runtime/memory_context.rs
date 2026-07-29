use crate::memory::store::MemoryStore;
use crate::memory::types::MemoryRecord;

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
pub async fn build_memory_prefix(store: &MemoryStore, query: &str) -> String {
    let records: Vec<MemoryRecord> =
        match crate::memory::retriever::retrieve_memories(store, query, Some(MAX_ENTRIES), None)
            .await
        {
            Ok(r) => r,
            Err(_) => return String::new(),
        };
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
