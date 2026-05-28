//! Provider dispatch.
//!
//! Each provider module under here builds a rig client, calls
//! `completion()`/`stream()` on the resulting `CompletionModel`, and lets the
//! shared helpers translate the result back into miumiu's `AssistantMessage`
//! / `StreamChunk` types. The conversion code is in `convert.rs` (request)
//! and `stream.rs` (streamed response).
//!
//! Provider strings accepted in config:
//!
//! - `"anthropic"`      → rig `anthropic::Client`
//! - `"openai"`         → rig `openai::CompletionsClient` (Chat Completions)
//! - `"openrouter"`     → `openai::CompletionsClient` with OpenRouter base URL
//! - `"deepseek"`       → rig `deepseek::Client`
//! - `"zai"`            → rig `zai::Client` (OpenAI-compatible)
//! - `"zai-anthropic"`  → rig `zai::AnthropicClient` (Anthropic-compatible)

pub mod anthropic;
pub mod convert;
pub mod deepseek;
pub mod helpers;
pub mod openai;
pub mod openrouter;
pub mod stream;
pub mod zai;
pub mod zai_anthropic;

use anyhow::{bail, Result};
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::config::ResolvedRoute;
use crate::llm::types::{AssistantMessage, ChatRequest, StreamChunk};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    OpenRouter,
    DeepSeek,
    ZAi,
    ZAiAnthropic,
}

impl ProviderKind {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "anthropic" => Self::Anthropic,
            "openai" => Self::OpenAi,
            "openrouter" => Self::OpenRouter,
            "deepseek" => Self::DeepSeek,
            "zai" => Self::ZAi,
            "zai-anthropic" | "zai_anthropic" => Self::ZAiAnthropic,
            other => bail!(
                "Unknown LLM provider: '{}'. Accepted: anthropic, openai, openrouter, deepseek, zai, zai-anthropic",
                other
            ),
        })
    }
}

pub async fn dispatch_chat(
    kind: ProviderKind,
    resolved: &ResolvedRoute,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    match kind {
        ProviderKind::Anthropic => anthropic::chat(resolved, api_key, req).await,
        ProviderKind::OpenAi => openai::chat(resolved, api_key, req).await,
        ProviderKind::OpenRouter => openrouter::chat(resolved, api_key, req).await,
        ProviderKind::DeepSeek => deepseek::chat(resolved, api_key, req).await,
        ProviderKind::ZAi => zai::chat(resolved, api_key, req).await,
        ProviderKind::ZAiAnthropic => zai_anthropic::chat(resolved, api_key, req).await,
    }
}

pub async fn dispatch_stream(
    kind: ProviderKind,
    resolved: &ResolvedRoute,
    api_key: &str,
    req: ChatRequest,
) -> Result<ReceiverStream<StreamChunk>> {
    match kind {
        ProviderKind::Anthropic => anthropic::stream(resolved, api_key, req).await,
        ProviderKind::OpenAi => openai::stream(resolved, api_key, req).await,
        ProviderKind::OpenRouter => openrouter::stream(resolved, api_key, req).await,
        ProviderKind::DeepSeek => deepseek::stream(resolved, api_key, req).await,
        ProviderKind::ZAi => zai::stream(resolved, api_key, req).await,
        ProviderKind::ZAiAnthropic => zai_anthropic::stream(resolved, api_key, req).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_providers() {
        for (s, k) in [
            ("anthropic", ProviderKind::Anthropic),
            ("openai", ProviderKind::OpenAi),
            ("openrouter", ProviderKind::OpenRouter),
            ("deepseek", ProviderKind::DeepSeek),
            ("zai", ProviderKind::ZAi),
            ("zai-anthropic", ProviderKind::ZAiAnthropic),
            ("zai_anthropic", ProviderKind::ZAiAnthropic),
        ] {
            assert_eq!(ProviderKind::parse(s).unwrap(), k);
        }
    }

    #[test]
    fn parse_unknown_provider_rejected() {
        assert!(ProviderKind::parse("nope").is_err());
    }
}
