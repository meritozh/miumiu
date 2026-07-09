use crate::memory::types::{MemoryRecord, MemoryStatus, MemoryTier};
use std::collections::{HashMap, HashSet};

pub trait DreamStore {
    fn upsert_record(&mut self, record: &MemoryRecord);
    fn get_record(&self, memory_id: &str) -> Option<MemoryRecord>;
    fn update_status(&mut self, memory_id: &str, status: MemoryStatus);
}

/// In-memory implementation of `DreamStore` backed by a `HashMap`. Used to run
/// the dream algorithm synchronously before persisting changes back to the real
/// database.
impl DreamStore for HashMap<String, MemoryRecord> {
    fn upsert_record(&mut self, record: &MemoryRecord) {
        self.insert(record.memory_id.clone(), record.clone());
    }

    fn get_record(&self, memory_id: &str) -> Option<MemoryRecord> {
        self.get(memory_id).cloned()
    }

    fn update_status(&mut self, memory_id: &str, status: MemoryStatus) {
        if let Some(rec) = self.get_mut(memory_id) {
            rec.status = status;
        }
    }
}

struct SynonymRule {
    words: &'static [&'static str],
    replacement: &'static str,
}

const SYNONYM_RULES: &[SynonymRule] = &[
    SynonymRule {
        words: &["prefer", "prefers"],
        replacement: "prefer",
    },
    SynonymRule {
        words: &["like", "likes"],
        replacement: "prefer",
    },
    SynonymRule {
        words: &["dislike", "dislikes"],
        replacement: "avoid",
    },
    SynonymRule {
        words: &["avoid", "avoids"],
        replacement: "avoid",
    },
    SynonymRule {
        words: &["hate", "hates"],
        replacement: "avoid",
    },
    SynonymRule {
        words: &["brief"],
        replacement: "concise",
    },
    SynonymRule {
        words: &["short"],
        replacement: "concise",
    },
    SynonymRule {
        words: &["concisely"],
        replacement: "concise",
    },
    SynonymRule {
        words: &[
            "bulletpoint",
            "bullet point",
            "bullet-point",
            "bullet points",
            "bullet-points",
        ],
        replacement: "bulletpoint",
    },
    SynonymRule {
        words: &["status update", "status updates"],
        replacement: "update",
    },
    SynonymRule {
        words: &["update", "updates"],
        replacement: "update",
    },
];

const DREAM_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "during", "for", "in", "is", "my", "of", "prefer", "the", "to", "user",
];

fn is_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !text.as_bytes()[start - 1].is_ascii_alphanumeric();
    let after_ok = end >= text.len() || !text.as_bytes()[end].is_ascii_alphanumeric();
    before_ok && after_ok
}

pub fn normalize_for_comparison(text: &str) -> String {
    let mut result = text.to_lowercase();

    for rule in SYNONYM_RULES {
        for &word in rule.words {
            let word_lower = word;
            let mut offset = 0;
            let mut new_result = String::with_capacity(result.len());
            let mut last_end = 0;
            while let Some(pos) = result[offset..].find(word_lower) {
                let abs_pos = offset + pos;
                let abs_end = abs_pos + word_lower.len();
                if is_word_boundary(&result, abs_pos, abs_end) {
                    new_result.push_str(&result[last_end..abs_pos]);
                    new_result.push_str(rule.replacement);
                    last_end = abs_end;
                    offset = abs_end;
                } else {
                    offset = abs_pos + 1;
                }
            }
            if last_end > 0 {
                new_result.push_str(&result[last_end..]);
                result = new_result;
            }
        }
    }

    result = result
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c.is_ascii_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>();

    let mut collapsed = String::with_capacity(result.len());
    let mut prev_space = false;
    for c in result.chars() {
        if c.is_ascii_whitespace() {
            if !prev_space && !collapsed.is_empty() {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(c);
            prev_space = false;
        }
    }
    collapsed.trim().to_string()
}

fn tokenize_for_dream(text: &str) -> HashSet<String> {
    let normalized = normalize_for_comparison(text);
    let stop_set: HashSet<&str> = DREAM_STOP_WORDS.iter().copied().collect();
    normalized
        .split_whitespace()
        .filter(|t| t.len() > 1 && !stop_set.contains(*t))
        .map(|t| t.to_string())
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct OverlapResult {
    pub overlap_score: f64,
    pub shared_count: usize,
}

pub fn compute_token_overlap(text_a: &str, text_b: &str) -> OverlapResult {
    let tokens_a = tokenize_for_dream(text_a);
    let tokens_b = tokenize_for_dream(text_b);
    if tokens_a.is_empty() || tokens_b.is_empty() {
        return OverlapResult {
            overlap_score: 0.0,
            shared_count: 0,
        };
    }

    let shared = tokens_a.intersection(&tokens_b).count();
    let min_size = tokens_a.len().min(tokens_b.len());
    OverlapResult {
        overlap_score: if min_size > 0 {
            shared as f64 / min_size as f64
        } else {
            0.0
        },
        shared_count: shared,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceDirection {
    Positive,
    Negative,
    Unknown,
}

pub fn detect_preference_direction(text: &str) -> PreferenceDirection {
    let normalized = normalize_for_comparison(text);
    for word in normalized.split_whitespace() {
        if word == "avoid" || word == "dislike" || word == "hate" {
            return PreferenceDirection::Negative;
        }
    }
    for word in normalized.split_whitespace() {
        if word == "prefer" {
            return PreferenceDirection::Positive;
        }
    }
    PreferenceDirection::Unknown
}

fn tier_rank(tier: MemoryTier) -> i64 {
    match tier {
        MemoryTier::Long => 3,
        MemoryTier::Middle => 2,
        MemoryTier::Short => 1,
    }
}

pub fn select_canonical<'a>(a: &'a MemoryRecord, b: &'a MemoryRecord) -> &'a MemoryRecord {
    if tier_rank(a.tier) != tier_rank(b.tier) {
        return if tier_rank(a.tier) > tier_rank(b.tier) {
            a
        } else {
            b
        };
    }
    if a.importance_score != b.importance_score {
        return if a.importance_score > b.importance_score {
            a
        } else {
            b
        };
    }
    if a.mention_count != b.mention_count {
        return if a.mention_count > b.mention_count {
            a
        } else {
            b
        };
    }
    if a.content.len() != b.content.len() {
        return if a.content.len() > b.content.len() {
            a
        } else {
            b
        };
    }
    if a.memory_id < b.memory_id {
        a
    } else {
        b
    }
}

fn merge_records(canonical: &MemoryRecord, duplicate: &MemoryRecord) -> MemoryRecord {
    let summary_parts: Vec<String> = {
        let mut parts = Vec::new();
        for summary in [&canonical.summary, &duplicate.summary]
            .into_iter()
            .flatten()
        {
            for p in summary.split(" / ") {
                let trimmed = p.trim().to_string();
                if !parts.contains(&trimmed) {
                    parts.push(trimmed);
                }
            }
        }
        parts
    };

    MemoryRecord {
        memory_id: canonical.memory_id.clone(),
        kind: canonical.kind,
        content: canonical.content.clone(),
        summary: if summary_parts.is_empty() {
            None
        } else {
            Some(summary_parts.join(" / "))
        },
        tier: if tier_rank(canonical.tier) >= tier_rank(duplicate.tier) {
            canonical.tier
        } else {
            duplicate.tier
        },
        status: canonical.status,
        source_type: canonical.source_type.clone(),
        importance_score: canonical.importance_score.max(duplicate.importance_score),
        core_identity_score: canonical
            .core_identity_score
            .max(duplicate.core_identity_score),
        mention_count: canonical.mention_count + duplicate.mention_count,
        reuse_count: canonical.reuse_count + duplicate.reuse_count,
        confidence: canonical.confidence.max(duplicate.confidence),
        stability_score: canonical.stability_score.max(duplicate.stability_score),
        contradiction_risk: canonical
            .contradiction_risk
            .max(duplicate.contradiction_risk),
        first_seen_at_ts: canonical.first_seen_at_ts.min(duplicate.first_seen_at_ts),
        last_seen_at_ts: canonical.last_seen_at_ts.max(duplicate.last_seen_at_ts),
        last_used_at_ts: max_nullable(canonical.last_used_at_ts, duplicate.last_used_at_ts),
        origin_event_id: canonical.origin_event_id.clone(),
    }
}

fn max_nullable(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (None, None) => None,
        (None, Some(v)) => Some(v),
        (Some(v), None) => Some(v),
        (Some(a), Some(b)) => Some(a.max(b)),
    }
}

#[derive(Debug, Clone)]
pub struct DreamBatchResult {
    pub merged_count: usize,
    pub superseded_count: usize,
    pub processed_ids: Vec<String>,
    /// IDs of memories that were marked as Merged (duplicates absorbed into a canonical record).
    pub merged_ids: Vec<String>,
}

pub fn run_dream_batch<S: DreamStore>(store: &mut S, candidate_ids: &[String]) -> DreamBatchResult {
    let records: Vec<MemoryRecord> = candidate_ids
        .iter()
        .filter_map(|id| store.get_record(id))
        .filter(|r| r.status == MemoryStatus::Active)
        .collect();

    let mut merged_count = 0usize;
    let superseded_count = 0usize;
    let mut merged_ids: HashSet<String> = HashSet::new();

    let mut content_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, record) in records.iter().enumerate() {
        let kind_str = match record.kind {
            crate::memory::types::MemoryKind::User => "user",
        };
        let key = format!(
            "{}\0{}\0{}",
            kind_str,
            record.source_type,
            normalize_for_comparison(&record.content)
        );
        content_groups.entry(key).or_default().push(idx);
    }

    for idxs in content_groups.values() {
        if idxs.len() < 2 {
            continue;
        }
        let mut canonical = records[idxs[0]].clone();
        for &idx in &idxs[1..] {
            let duplicate = records[idx].clone();
            canonical = merge_records(&canonical, &duplicate);
            store.upsert_record(&canonical);
            store.update_status(&duplicate.memory_id, MemoryStatus::Merged);
            merged_ids.insert(duplicate.memory_id.clone());
            merged_count += 1;
        }
    }

    let remaining: Vec<usize> = (0..records.len())
        .filter(|&i| !merged_ids.contains(&records[i].memory_id))
        .collect();

    for outer_pos in 0..remaining.len() {
        let i = remaining[outer_pos];
        if merged_ids.contains(&records[i].memory_id) {
            continue;
        }
        for &j in remaining.iter().skip(outer_pos + 1) {
            if merged_ids.contains(&records[j].memory_id) {
                continue;
            }

            let overlap = compute_token_overlap(&records[i].content, &records[j].content);
            if overlap.overlap_score < 0.75 || overlap.shared_count < 2 {
                continue;
            }

            let dir_a = detect_preference_direction(&records[i].content);
            let dir_b = detect_preference_direction(&records[j].content);
            if dir_a != PreferenceDirection::Unknown
                && dir_b != PreferenceDirection::Unknown
                && dir_a != dir_b
            {
                continue;
            }

            let canonical_ptr = select_canonical(&records[i], &records[j]);
            let (canonical_idx, dup_idx) = if std::ptr::eq(canonical_ptr, &records[i]) {
                (i, j)
            } else {
                (j, i)
            };

            let merged = merge_records(&records[canonical_idx], &records[dup_idx]);
            let dup_id = records[dup_idx].memory_id.clone();
            store.upsert_record(&merged);
            store.update_status(&dup_id, MemoryStatus::Merged);
            merged_ids.insert(dup_id);
            merged_count += 1;
        }
    }

    DreamBatchResult {
        merged_count,
        superseded_count,
        processed_ids: candidate_ids.to_vec(),
        merged_ids: merged_ids.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::types::MemoryKind;

    fn make_record(id: &str, content: &str, tier: MemoryTier) -> MemoryRecord {
        MemoryRecord {
            memory_id: id.to_string(),
            kind: MemoryKind::User,
            content: content.to_string(),
            summary: None,
            tier,
            status: MemoryStatus::Active,
            source_type: "test".to_string(),
            importance_score: 0.5,
            core_identity_score: 0.5,
            mention_count: 1,
            reuse_count: 0,
            confidence: 0.5,
            stability_score: 0.5,
            contradiction_risk: 0.0,
            first_seen_at_ts: 1000,
            last_seen_at_ts: 2000,
            last_used_at_ts: None,
            origin_event_id: None,
        }
    }

    #[test]
    fn test_normalize_prefers() {
        let result = normalize_for_comparison("I prefer short answers");
        assert!(result.contains("prefer"), "got: {result}");
        assert!(result.contains("concise"), "got: {result}");
    }

    #[test]
    fn test_normalize_strips_non_alnum() {
        let result = normalize_for_comparison("Hello, World! 123");
        assert_eq!(result, "hello world 123");
    }

    #[test]
    fn test_normalize_synonyms() {
        let result = normalize_for_comparison("I likes brief bullet-point answers");
        assert!(result.contains("prefer"), "got: {result}");
        assert!(result.contains("concise"), "got: {result}");
        assert!(result.contains("bulletpoint"), "got: {result}");
    }

    #[test]
    fn test_normalize_likes_to_prefer() {
        let result = normalize_for_comparison("I like pizza");
        assert!(result.contains("prefer"), "got: {result}");
    }

    #[test]
    fn test_normalize_dislikes_to_avoid() {
        let result = normalize_for_comparison("I dislikes verbose output");
        assert!(result.contains("avoid"), "got: {result}");
    }

    #[test]
    fn test_normalize_updates_to_update() {
        let result = normalize_for_comparison("status updates are useful");
        assert!(result.contains("update"), "got: {result}");
    }

    #[test]
    fn test_token_overlap_identical() {
        let result = compute_token_overlap("hello world foo", "hello world foo");
        assert_eq!(result.overlap_score, 1.0);
        assert_eq!(result.shared_count, 3);
    }

    #[test]
    fn test_token_overlap_partial() {
        let result = compute_token_overlap("hello world foo", "hello world bar");
        assert!(result.overlap_score > 0.0);
        assert!(result.overlap_score < 1.0);
        assert_eq!(result.shared_count, 2);
    }

    #[test]
    fn test_token_overlap_empty() {
        let result = compute_token_overlap("", "hello world");
        assert_eq!(result.overlap_score, 0.0);
        assert_eq!(result.shared_count, 0);
    }

    #[test]
    fn test_token_overlap_stop_words() {
        let result = compute_token_overlap("a an the", "a an the");
        assert_eq!(result.overlap_score, 0.0);
    }

    #[test]
    fn test_preference_positive() {
        assert_eq!(
            detect_preference_direction("I prefer dark mode"),
            PreferenceDirection::Positive
        );
    }

    #[test]
    fn test_preference_negative() {
        assert_eq!(
            detect_preference_direction("I dislike verbose output"),
            PreferenceDirection::Negative
        );
    }

    #[test]
    fn test_preference_unknown() {
        assert_eq!(
            detect_preference_direction("The weather is nice"),
            PreferenceDirection::Unknown
        );
    }

    #[test]
    fn test_select_canonical_higher_tier() {
        let a = make_record("a", "content", MemoryTier::Short);
        let b = make_record("b", "content", MemoryTier::Long);
        assert_eq!(select_canonical(&a, &b).memory_id, "b");
    }

    #[test]
    fn test_select_canonical_importance() {
        let mut a = make_record("a", "content", MemoryTier::Short);
        let mut b = make_record("b", "content", MemoryTier::Short);
        a.importance_score = 0.8;
        b.importance_score = 0.5;
        assert_eq!(select_canonical(&a, &b).memory_id, "a");
    }

    #[test]
    fn test_select_canonical_mention_count() {
        let mut a = make_record("a", "content", MemoryTier::Short);
        let mut b = make_record("b", "content", MemoryTier::Short);
        a.importance_score = 0.5;
        b.importance_score = 0.5;
        a.mention_count = 5;
        b.mention_count = 2;
        assert_eq!(select_canonical(&a, &b).memory_id, "a");
    }

    #[test]
    fn test_select_canonical_content_length() {
        let mut a = make_record("a", "short", MemoryTier::Short);
        let mut b = make_record("b", "longer content here", MemoryTier::Short);
        a.importance_score = 0.5;
        b.importance_score = 0.5;
        a.mention_count = 1;
        b.mention_count = 1;
        assert_eq!(select_canonical(&a, &b).memory_id, "b");
    }

    #[test]
    fn test_select_canonical_memory_id_tiebreak() {
        let a = make_record("aaa", "same", MemoryTier::Short);
        let b = make_record("bbb", "same", MemoryTier::Short);
        assert_eq!(select_canonical(&a, &b).memory_id, "aaa");
    }

    struct MockStore {
        records: HashMap<String, MemoryRecord>,
    }

    impl MockStore {
        fn new() -> Self {
            Self {
                records: HashMap::new(),
            }
        }
    }

    impl DreamStore for MockStore {
        fn upsert_record(&mut self, record: &MemoryRecord) {
            self.records
                .insert(record.memory_id.clone(), record.clone());
        }

        fn get_record(&self, memory_id: &str) -> Option<MemoryRecord> {
            self.records.get(memory_id).cloned()
        }

        fn update_status(&mut self, memory_id: &str, status: MemoryStatus) {
            if let Some(r) = self.records.get_mut(memory_id) {
                r.status = status;
            }
        }
    }

    #[test]
    fn test_dream_batch_exact_duplicates() {
        let mut store = MockStore::new();
        let r1 = make_record("r1", "I prefer dark mode", MemoryTier::Short);
        let r2 = make_record("r2", "I prefer dark mode", MemoryTier::Short);
        store.upsert_record(&r1);
        store.upsert_record(&r2);

        let result = run_dream_batch(&mut store, &["r1".to_string(), "r2".to_string()]);
        assert_eq!(result.merged_count, 1);
        assert_eq!(store.get_record("r2").unwrap().status, MemoryStatus::Merged);
    }

    #[test]
    fn test_dream_batch_near_duplicates() {
        let mut store = MockStore::new();
        let r1 = make_record("r1", "I prefer dark mode for coding", MemoryTier::Short);
        let r2 = make_record(
            "r2",
            "I prefer dark mode for coding sessions",
            MemoryTier::Short,
        );
        store.upsert_record(&r1);
        store.upsert_record(&r2);

        let result = run_dream_batch(&mut store, &["r1".to_string(), "r2".to_string()]);
        assert_eq!(result.merged_count, 1);
    }

    #[test]
    fn test_dream_batch_direction_conflict() {
        let mut store = MockStore::new();
        let r1 = make_record("r1", "I prefer dark mode", MemoryTier::Short);
        let r2 = make_record("r2", "I dislike dark mode", MemoryTier::Short);
        store.upsert_record(&r1);
        store.upsert_record(&r2);

        let result = run_dream_batch(&mut store, &["r1".to_string(), "r2".to_string()]);
        assert_eq!(result.merged_count, 0);
    }

    #[test]
    fn test_dream_batch_no_duplicates() {
        let mut store = MockStore::new();
        let r1 = make_record("r1", "I like pizza", MemoryTier::Short);
        let r2 = make_record("r2", "The Eiffel tower is tall", MemoryTier::Short);
        store.upsert_record(&r1);
        store.upsert_record(&r2);

        let result = run_dream_batch(&mut store, &["r1".to_string(), "r2".to_string()]);
        assert_eq!(result.merged_count, 0);
    }

    #[test]
    fn test_dream_batch_skips_non_active() {
        let mut store = MockStore::new();
        let mut r1 = make_record("r1", "test content", MemoryTier::Short);
        r1.status = MemoryStatus::Merged;
        store.upsert_record(&r1);

        let result = run_dream_batch(&mut store, &["r1".to_string()]);
        assert_eq!(result.merged_count, 0);
    }

    #[test]
    fn test_dream_batch_merge_accumulates_counts() {
        let mut store = MockStore::new();
        let mut r1 = make_record("r1", "I prefer dark mode", MemoryTier::Short);
        let mut r2 = make_record("r2", "I prefer dark mode", MemoryTier::Short);
        r1.mention_count = 3;
        r2.mention_count = 2;
        store.upsert_record(&r1);
        store.upsert_record(&r2);

        let result = run_dream_batch(&mut store, &["r1".to_string(), "r2".to_string()]);
        assert_eq!(result.merged_count, 1);
        let merged = store.get_record("r1").unwrap();
        assert_eq!(merged.mention_count, 5);
    }
}
