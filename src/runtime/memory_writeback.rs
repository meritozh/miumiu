use crate::llm::router::LlmRouter;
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
    origin_event_id: Option<&str>,
    router: Option<&Arc<LlmRouter>>,
) -> anyhow::Result<()> {
    // Extract memory candidates.
    let extract = extractor::create_llm_extractor(router.cloned());
    let candidates = extract(user_text.to_string()).await;

    // Create a judge for scoring.
    let score = judge::create_llm_judge(router.cloned());
    let mut failures = Vec::new();

    for candidate in candidates {
        // Skip empty or trivial content.
        let content = candidate.content.trim();
        if content.is_empty() || content.len() < 3 {
            continue;
        }

        // Score the candidate using the LLM judge (or heuristic fallback).
        let scores = score(content.to_string()).await;

        if !should_admit(&scores) {
            store
                .insert_audit_entry(
                    "memory_candidate_rejected",
                    None,
                    Some(serde_json::json!({
                        "importance": scores.importance_score,
                        "core_identity": scores.core_identity_score,
                        "contradiction_risk": scores.contradiction_risk,
                        "confidence": scores.confidence,
                        "session_id": session_id,
                    })),
                    "writeback",
                )
                .await;
            continue;
        }

        if let Err(error) = store
            .remember_candidate(&candidate, &scores, session_id, origin_event_id)
            .await
        {
            tracing::warn!(content = %content, "memory writeback failed: {error}");
            failures.push(error.to_string());
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        anyhow::bail!(
            "{} memory candidate(s) failed: {}",
            failures.len(),
            failures.join("; ")
        )
    }
}

fn should_admit(scores: &crate::memory::types::JudgeScores) -> bool {
    scores.confidence >= 0.25
        && scores.contradiction_risk < 0.95
        && (scores.importance_score >= 0.4 || scores.core_identity_score >= 0.5)
}

#[cfg(test)]
mod tests {
    use super::should_admit;
    use crate::memory::types::JudgeScores;

    #[test]
    fn admission_requires_value_and_minimum_confidence() {
        assert!(should_admit(&JudgeScores {
            importance_score: 0.7,
            core_identity_score: 0.1,
            contradiction_risk: 0.2,
            confidence: 0.8,
        }));
        assert!(!should_admit(&JudgeScores {
            importance_score: 0.2,
            core_identity_score: 0.1,
            contradiction_risk: 0.2,
            confidence: 0.9,
        }));
        assert!(!should_admit(&JudgeScores {
            importance_score: 0.9,
            core_identity_score: 0.9,
            contradiction_risk: 0.2,
            confidence: 0.1,
        }));
    }
}
