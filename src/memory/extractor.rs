use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use std::collections::HashMap;

use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{ChatMessage, ChatRequest, TaskType};
use crate::memory::types::{MemoryCandidate, MemoryKind};

const EXTRACTOR_SYSTEM_PROMPT: &str = "\
You are a memory extraction agent. Given conversation text, extract discrete \
facts about the user as a JSON array. Each item should have:\n\
- content: The fact as a standalone statement\n\
- summary: A brief 1-line summary (or null)\n\
- kind: Always \"user\"\n\
- sourceType: \"chat\"\n\
\n\
Extract only personal facts, preferences, and identity information. Skip \
greetings and transient conversation. Return ONLY valid JSON array, no explanation.";

/// Heuristic-based fallback: wraps the entire text as a single memory candidate.
pub fn fallback_extract(text: &str) -> Vec<MemoryCandidate> {
    vec![MemoryCandidate {
        content: text.to_string(),
        summary: None,
        kind: MemoryKind::User,
        source_type: "chat".to_string(),
        source_session_id: None,
        metadata: HashMap::new(),
    }]
}

async fn extract_via_llm(router: &LlmRouter, text: &str) -> anyhow::Result<Vec<MemoryCandidate>> {
    let request = ChatRequest {
        messages: vec![
            ChatMessage::System(EXTRACTOR_SYSTEM_PROMPT.to_string()),
            ChatMessage::User(text.to_string()),
        ],
        task_type: TaskType::MemoryExtract,
        system_prompt: None,
        temperature: Some(0.0),
        max_tokens: Some(1000),
        tools: Vec::new(),
    };
    let response = router.chat(request).await?;
    let response_text = response.content.unwrap_or_default();
    parse_candidates(&response_text, text)
}

fn parse_candidates(
    response_text: &str,
    original_text: &str,
) -> anyhow::Result<Vec<MemoryCandidate>> {
    let parsed: Vec<serde_json::Value> = serde_json::from_str(response_text)?;
    Ok(parsed
        .into_iter()
        .map(|item| MemoryCandidate {
            content: item
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or(original_text)
                .to_string(),
            summary: item
                .get("summary")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            kind: MemoryKind::User,
            source_type: item
                .get("sourceType")
                .and_then(|v| v.as_str())
                .unwrap_or("chat")
                .to_string(),
            source_session_id: None,
            metadata: HashMap::new(),
        })
        .collect())
}

/// Creates an LLM-backed extractor. Returns a closure that calls the LLM to extract
/// memory candidates, falling back to heuristic extraction on failure or missing router.
pub fn create_llm_extractor(
    router: Option<Arc<LlmRouter>>,
) -> impl Fn(String) -> Pin<Box<dyn Future<Output = Vec<MemoryCandidate>> + Send>> + Send + Sync {
    move |text: String| {
        let router = router.clone();
        Box::pin(async move {
            let Some(router) = router else {
                return fallback_extract(&text);
            };
            match extract_via_llm(&router, &text).await {
                Ok(candidates) => candidates,
                Err(_) => fallback_extract(&text),
            }
        })
    }
}

/// Extract memory candidates from text using heuristic fallback.
pub fn extract_candidates(text: &str) -> Vec<MemoryCandidate> {
    fallback_extract(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fallback_extract_basic() {
        let candidates = fallback_extract("My name is Alice");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].content, "My name is Alice");
        assert_eq!(candidates[0].source_type, "chat");
        assert_eq!(candidates[0].kind, MemoryKind::User);
    }

    #[test]
    fn test_fallback_extract_empty() {
        let candidates = fallback_extract("");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].content, "");
    }

    #[test]
    fn test_fallback_extract_preserves_text() {
        let text = "Hello! I prefer dark mode and my name is Bob.";
        let candidates = fallback_extract(text);
        assert_eq!(candidates[0].content, text);
        assert!(candidates[0].summary.is_none());
        assert_eq!(candidates[0].source_type, "chat");
    }

    #[test]
    fn test_extract_candidates_delegates_to_fallback() {
        let candidates = extract_candidates("test");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].content, "test");
    }

    #[test]
    fn valid_empty_llm_result_stays_empty() {
        let candidates = parse_candidates("[]", "transient request").unwrap();
        assert!(candidates.is_empty());
    }
}
