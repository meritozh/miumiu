use std::collections::HashSet;

use crate::memory::store::MemoryStore;
use crate::memory::types::{MemoryRecord, MemoryStatus};

/// Common English stop words excluded from tokenization.
pub const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "for", "help", "i", "is", "me", "my", "of", "on", "please", "should", "the",
    "to", "what", "with",
];

/// Tokenize text into a set of lowercase alphanumeric tokens,
/// filtering out stop words and single-character tokens.
pub fn tokenize(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() > 1 && !STOP_WORDS.contains(t))
        .map(|s| s.to_string())
        .collect()
}

/// Compute the base retrieval score using importance/confidence/mention/contradiction weights.
pub fn get_base_retrieval_score(
    importance: f64,
    confidence: f64,
    mention_count: i64,
    contradiction_risk: f64,
) -> f64 {
    importance * 0.45 + confidence * 0.25 + mention_count.min(10) as f64 * 0.04
        - contradiction_risk * 0.35
}

fn lexical_overlap(text: &str, query_tokens: &HashSet<String>) -> f64 {
    if text.is_empty() || query_tokens.is_empty() {
        return 0.0;
    }
    let text_tokens = tokenize(text);
    if text_tokens.is_empty() {
        return 0.0;
    }
    let shared = query_tokens.intersection(&text_tokens).count() as f64;
    shared / query_tokens.len() as f64
}

fn lexical_boost(record: &MemoryRecord, query_tokens: &HashSet<String>) -> f64 {
    let summary_str = record.summary.as_deref().unwrap_or("");
    lexical_overlap(&record.content, query_tokens) * 0.3
        + lexical_overlap(summary_str, query_tokens) * 0.2
}

fn is_relevant(
    record: &MemoryRecord,
    query_tokens: &HashSet<String>,
    query_date: Option<&str>,
) -> bool {
    lexical_boost(record, query_tokens) > 0.0 || date_boost(record, query_date) > 0.0
}

fn date_boost(record: &MemoryRecord, query_date: Option<&str>) -> f64 {
    let Some(qd) = query_date else {
        return 0.0;
    };
    let record_date = chrono::TimeZone::timestamp_opt(&chrono::Utc, record.last_seen_at_ts, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    if record_date == qd {
        0.35
    } else {
        0.0
    }
}

fn score_and_rank(
    records: Vec<MemoryRecord>,
    query_tokens: &HashSet<String>,
    query_date: Option<&str>,
) -> Vec<MemoryRecord> {
    let mut scored: Vec<(f64, MemoryRecord)> = records
        .into_iter()
        .map(|r| {
            let score = get_base_retrieval_score(
                r.importance_score,
                r.confidence,
                r.mention_count,
                r.contradiction_risk,
            ) + lexical_boost(&r, query_tokens)
                + date_boost(&r, query_date);
            (score, r)
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(_, r)| r).collect()
}

/// Retrieve relevant memories using recall candidates plus token-overlap scoring.
/// Falls back to relevant active records when recall returns no usable match.
pub async fn retrieve_memories(
    store: &MemoryStore,
    query: &str,
    limit: Option<usize>,
    date: Option<&str>,
) -> anyhow::Result<Vec<MemoryRecord>> {
    let limit = limit.unwrap_or(25);
    let query_tokens = tokenize(query);

    let fts_results = store.fts_search(query, Some(limit)).await?;
    let relevant = fts_results
        .into_iter()
        .filter(|record| is_relevant(record, &query_tokens, date))
        .collect::<Vec<_>>();
    if !relevant.is_empty() {
        let ranked = score_and_rank(relevant, &query_tokens, date);
        return Ok(ranked.into_iter().take(limit).collect());
    }

    let all_active = store
        .list_records(None, Some(MemoryStatus::Active))
        .await?
        .into_iter()
        .filter(|record| is_relevant(record, &query_tokens, date))
        .collect();
    let ranked = score_and_rank(all_active, &query_tokens, date);
    Ok(ranked.into_iter().take(limit).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tokenize_basic() {
        let tokens = tokenize("Hello World");
        assert!(tokens.contains("hello"));
        assert!(tokens.contains("world"));
        assert_eq!(tokens.len(), 2);
    }

    #[test]
    fn test_tokenize_filters_stop_words() {
        let tokens = tokenize("I want to help the user");
        assert!(!tokens.contains("i"));
        assert!(!tokens.contains("to"));
        assert!(!tokens.contains("help"));
        assert!(!tokens.contains("the"));
        assert!(tokens.contains("want"));
        assert!(tokens.contains("user"));
    }

    #[test]
    fn test_tokenize_filters_single_chars() {
        let tokens = tokenize("a b cd ef");
        assert!(!tokens.contains("a"));
        assert!(!tokens.contains("b"));
        assert!(tokens.contains("cd"));
        assert!(tokens.contains("ef"));
    }

    #[test]
    fn test_tokenize_alphanumeric_extraction() {
        let tokens = tokenize("hello123 world_456");
        assert!(tokens.contains("hello123"));
        assert!(tokens.contains("world"));
        assert!(tokens.contains("456"));
    }

    #[test]
    fn test_tokenize_empty() {
        let tokens = tokenize("");
        assert!(tokens.is_empty());
    }

    #[test]
    fn test_get_base_retrieval_score() {
        let score = get_base_retrieval_score(1.0, 1.0, 10, 0.0);
        // 1.0*0.45 + 1.0*0.25 + 10*0.04 - 0.0*0.35 = 1.10
        assert!((score - 1.10).abs() < 1e-10);
    }

    #[test]
    fn test_get_base_retrieval_score_with_contradiction() {
        let score = get_base_retrieval_score(1.0, 1.0, 5, 1.0);
        // 1.0*0.45 + 1.0*0.25 + 5*0.04 - 1.0*0.35 = 0.55
        assert!((score - 0.55).abs() < 1e-10);
    }

    #[test]
    fn test_get_base_retrieval_score_caps_mentions() {
        let s1 = get_base_retrieval_score(0.5, 0.5, 10, 0.0);
        let s2 = get_base_retrieval_score(0.5, 0.5, 100, 0.0);
        assert!((s1 - s2).abs() < 1e-10);
    }
}
