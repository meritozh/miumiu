use crate::memory::semantic::RecalledMemory;
use crate::memory::store::MemoryStore;

/// Compatibility entry point for operator-facing searches.
///
/// Relevance and ordering come from mmdb's native fused evidence. In
/// particular, there is no second ASCII-only overlap gate that can discard
/// CJK or semantic/vector matches.
pub async fn retrieve_memories(
    store: &MemoryStore,
    query: &str,
    limit: Option<usize>,
    _date: Option<&str>,
) -> anyhow::Result<Vec<RecalledMemory>> {
    Ok(store
        .recall_memories(query, limit.unwrap_or(25), None)
        .await?
        .memories)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mmdb::Database;
    use std::sync::Arc;

    #[tokio::test]
    async fn cjk_recall_is_not_discarded_by_an_outer_tokenizer() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(Arc::new(Database::open(tmp.path().join("store")).unwrap()));
        store.write_memory("我最喜欢乌龙茶", "test").await.unwrap();

        let results = retrieve_memories(&store, "喜欢什么茶", Some(5), None)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].content, "我最喜欢乌龙茶");
    }
}
