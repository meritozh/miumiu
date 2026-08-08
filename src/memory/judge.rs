use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{ChatMessage, ChatRequest, TaskType};
use crate::memory::types::JudgeScores;

pub const IDENTITY_SIGNALS: &[&str] = &[
    "call the user",
    "name the user",
    "identity",
    "soul",
    "my name is",
    "i am",
    "call me",
    "preferred name",
    "user's name",
    "我叫",
    "我的名字",
    "请叫我",
    "私の名前",
    "と呼んで",
];

const JUDGE_SYSTEM_PROMPT: &str = "\
You are a memory scoring judge. Given a memory about a user, return a JSON \
object with these scores (each 0.0 to 1.0):\n\
- importanceScore: How important is this information for understanding and assisting the user?\n\
- coreIdentityScore: How central is this to the user's identity (name, role, core values)?\n\
- contradictionRisk: How likely is this to contradict existing knowledge?\n\
- confidence: How confident are you in these scores?\n\
\n\
Return ONLY valid JSON, no explanation.";

/// Heuristic-based quality scoring. Identity-related content gets high scores;
/// everything else gets moderate defaults.
pub fn heuristic_judge(content: &str) -> JudgeScores {
    let lower = content.to_lowercase();
    let is_identity = IDENTITY_SIGNALS.iter().any(|s| lower.contains(s));
    if is_identity {
        JudgeScores {
            importance_score: 0.95,
            core_identity_score: 0.92,
            contradiction_risk: 0.05,
            confidence: 0.6,
        }
    } else {
        JudgeScores {
            importance_score: 0.65,
            core_identity_score: 0.35,
            contradiction_risk: 0.2,
            confidence: 0.5,
        }
    }
}

fn clamp(value: f64, min: f64, max: f64) -> f64 {
    value.max(min).min(max)
}

async fn judge_via_llm(router: &LlmRouter, content: &str) -> anyhow::Result<JudgeScores> {
    let request = ChatRequest {
        messages: vec![
            ChatMessage::System(JUDGE_SYSTEM_PROMPT.to_string()),
            ChatMessage::User(content.to_string()),
        ],
        task_type: TaskType::MemoryJudge,
        system_prompt: None,
        temperature: Some(0.0),
        max_tokens: Some(200),
        tools: Vec::new(),
    };
    let response = router.chat(request).await?;
    let response_text = response.content.unwrap_or_default();
    let parsed: serde_json::Value = serde_json::from_str(&response_text)?;
    Ok(JudgeScores {
        importance_score: clamp(parsed["importanceScore"].as_f64().unwrap_or(0.65), 0.0, 1.0),
        core_identity_score: clamp(
            parsed["coreIdentityScore"].as_f64().unwrap_or(0.35),
            0.0,
            1.0,
        ),
        contradiction_risk: clamp(
            parsed["contradictionRisk"].as_f64().unwrap_or(0.2),
            0.0,
            1.0,
        ),
        confidence: clamp(parsed["confidence"].as_f64().unwrap_or(0.5), 0.0, 1.0),
    })
}

/// Creates an LLM-backed judge. Returns a closure that scores memory content,
/// falling back to heuristic scoring on failure or missing router.
pub fn create_llm_judge(
    router: Option<Arc<LlmRouter>>,
) -> impl Fn(String) -> Pin<Box<dyn Future<Output = JudgeScores> + Send>> + Send + Sync {
    move |content: String| {
        let router = router.clone();
        Box::pin(async move {
            let Some(router) = router else {
                return heuristic_judge(&content);
            };
            match judge_via_llm(&router, &content).await {
                Ok(scores) => scores,
                Err(_) => heuristic_judge(&content),
            }
        })
    }
}

/// Score memory content using heuristic fallback.
pub fn judge_candidate(content: &str) -> JudgeScores {
    heuristic_judge(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_heuristic_identity_content() {
        let scores = heuristic_judge("My name is Alice");
        assert!((scores.importance_score - 0.95).abs() < 1e-10);
        assert!((scores.core_identity_score - 0.92).abs() < 1e-10);
        assert!((scores.contradiction_risk - 0.05).abs() < 1e-10);
        assert!((scores.confidence - 0.6).abs() < 1e-10);
    }

    #[test]
    fn test_heuristic_call_me() {
        let scores = heuristic_judge("Please call me Bob");
        assert!((scores.importance_score - 0.95).abs() < 1e-10);
        assert!((scores.core_identity_score - 0.92).abs() < 1e-10);
    }

    #[test]
    fn test_heuristic_non_identity() {
        let scores = heuristic_judge("The weather is nice today");
        assert!((scores.importance_score - 0.65).abs() < 1e-10);
        assert!((scores.core_identity_score - 0.35).abs() < 1e-10);
        assert!((scores.contradiction_risk - 0.2).abs() < 1e-10);
        assert!((scores.confidence - 0.5).abs() < 1e-10);
    }

    #[test]
    fn test_heuristic_preferred_name() {
        let scores = heuristic_judge("My preferred name is Alex");
        assert!((scores.importance_score - 0.95).abs() < 1e-10);
    }

    #[test]
    fn test_heuristic_multilingual_identity() {
        for content in ["我叫小雨", "我的名字是小雨", "私の名前はミウです"] {
            let scores = heuristic_judge(content);
            assert!(scores.core_identity_score >= 0.9, "{content}");
            assert!(scores.importance_score >= 0.9, "{content}");
        }
    }

    #[test]
    fn test_heuristic_i_am_signal() {
        let scores = heuristic_judge("I am a software engineer");
        assert!((scores.importance_score - 0.95).abs() < 1e-10);
    }

    #[test]
    fn test_judge_candidate_delegates() {
        let scores = judge_candidate("call me test");
        assert!((scores.importance_score - 0.95).abs() < 1e-10);
    }

    #[test]
    fn test_clamp() {
        assert!((clamp(1.5, 0.0, 1.0) - 1.0).abs() < 1e-10);
        assert!((clamp(-0.5, 0.0, 1.0) - 0.0).abs() < 1e-10);
        assert!((clamp(0.5, 0.0, 1.0) - 0.5).abs() < 1e-10);
    }
}
