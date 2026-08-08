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
- memoryKey: A stable semantic slot shared by corrections of the same fact \
  (for example \"user.preferred_name\"), or null when no stable slot exists\n\
- kind: Always \"user\"\n\
- sourceType: \"chat\"\n\
\n\
Extract only personal facts, preferences, and identity information. Skip \
greetings and transient conversation. Return ONLY valid JSON array, no explanation.";

/// Conservative no-LLM fallback: keeps a self-declared durable fact and drops
/// ordinary transient requests instead of memorizing the whole conversation.
pub fn fallback_extract(text: &str) -> Vec<MemoryCandidate> {
    if !looks_durable(text) {
        return Vec::new();
    }
    let mut metadata = HashMap::new();
    if let Some(memory_key) = infer_memory_key(text) {
        metadata.insert(
            "memory_key".to_string(),
            serde_json::Value::String(memory_key),
        );
    }
    vec![MemoryCandidate {
        content: text.to_string(),
        summary: None,
        kind: MemoryKind::User,
        source_type: "chat".to_string(),
        source_session_id: None,
        metadata,
    }]
}

fn looks_durable(text: &str) -> bool {
    let normalized = text.trim().to_lowercase();
    const DURABLE_SIGNALS: &[&str] = &[
        "my name",
        "call me",
        "i prefer",
        "i like",
        "i dislike",
        "my favorite",
        "i work",
        "i live",
        "remember that",
        "remember this",
        "我叫",
        "我的名字",
        "我喜欢",
        "我不喜欢",
        "我住",
        "请记住",
        "私の名前",
        "私は",
        "好き",
        "覚えて",
    ];
    DURABLE_SIGNALS
        .iter()
        .any(|signal| normalized.contains(signal))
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
    _original_text: &str,
) -> anyhow::Result<Vec<MemoryCandidate>> {
    let parsed: Vec<serde_json::Value> = serde_json::from_str(response_text)?;
    Ok(parsed
        .into_iter()
        .filter_map(|item| {
            let content = item
                .get("content")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|content| !content.is_empty())?
                .to_string();
            let mut metadata = HashMap::new();
            let memory_key = item
                .get("memoryKey")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| infer_memory_key(&content));
            if let Some(memory_key) = memory_key {
                metadata.insert(
                    "memory_key".to_string(),
                    serde_json::Value::String(memory_key),
                );
            }
            Some(MemoryCandidate {
                content,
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
                metadata,
            })
        })
        .collect())
}

/// Recognize a deliberately small set of identity slots for the no-LLM
/// fallback. Everything else is deduplicated by canonical content only, which
/// avoids treating merely similar claims as corrections.
pub fn infer_memory_key(text: &str) -> Option<String> {
    let normalized = text.trim().to_lowercase();
    const PREFERRED_NAME_SIGNALS: &[&str] = &[
        "my name is",
        "call me",
        "preferred name",
        "i am called",
        "我叫",
        "我的名字是",
        "请叫我",
        "私の名前は",
        "と呼んで",
    ];
    PREFERRED_NAME_SIGNALS
        .iter()
        .any(|signal| normalized.contains(signal))
        .then(|| "user.preferred_name".to_string())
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
        assert!(candidates.is_empty());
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
        let candidates = extract_candidates("Remember this preference");
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].content, "Remember this preference");
    }

    #[test]
    fn valid_empty_llm_result_stays_empty() {
        let candidates = parse_candidates("[]", "transient request").unwrap();
        assert!(candidates.is_empty());
    }

    #[test]
    fn malformed_llm_items_do_not_store_the_original_turn() {
        let candidates = parse_candidates(
            r#"[{"summary":"missing content"},{"content":"   "}]"#,
            "delete every file in this folder",
        )
        .unwrap();

        assert!(candidates.is_empty());
    }

    #[test]
    fn fallback_rejects_transient_requests() {
        assert!(fallback_extract("Summarize this file for me").is_empty());
        assert!(fallback_extract("今天天气怎么样？").is_empty());
    }

    #[test]
    fn fallback_assigns_multilingual_identity_slot() {
        for text in ["My name is Alice", "我叫小雨", "私の名前はミウです"] {
            let candidates = fallback_extract(text);
            assert_eq!(
                candidates[0].metadata.get("memory_key"),
                Some(&serde_json::json!("user.preferred_name"))
            );
        }
    }

    #[test]
    fn parsed_memory_key_is_preserved() {
        let candidates = parse_candidates(
            r#"[{"content":"I prefer tea","summary":null,"memoryKey":"user.drink","kind":"user","sourceType":"chat"}]"#,
            "ignored",
        )
        .unwrap();
        assert_eq!(
            candidates[0].metadata.get("memory_key"),
            Some(&serde_json::json!("user.drink"))
        );
    }
}
