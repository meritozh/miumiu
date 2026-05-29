//! Provider dispatch.
//!
//! Each provider module under here builds a rig client, calls
//! `completion()`/`stream()` on the resulting `CompletionModel`, and lets the
//! shared helpers translate the result back into miumiu's `AssistantMessage`
//! / `StreamChunk` types. The conversion code is in `convert.rs` (request)
//! and `stream.rs` (streamed response).
//!
//! Routing decisions (which provider, which model, which key) come from the
//! `Registry`; each `dispatch_*` call receives a `RoutedModel<'_>` that
//! carries the resolved provider entry, model info, and route.

pub mod anthropic;
pub mod convert;
pub mod deepseek;
pub mod helpers;
pub mod openai;
pub mod openrouter;
pub mod stream;
pub mod zai;
pub mod zai_anthropic;

use anyhow::Result;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId, StreamChunk};

/// Internal alias for `ProviderId` used at the dispatch boundary. Keeping a
/// distinct type lets each provider's wrapper hold its own routing logic
/// without leaking the public `ProviderId` into its signature.
pub type ProviderKind = ProviderId;

pub async fn dispatch_chat(
    kind: ProviderKind,
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    match kind {
        ProviderId::Anthropic => anthropic::chat(routed, api_key, req).await,
        ProviderId::OpenAi => openai::chat(routed, api_key, req).await,
        ProviderId::OpenRouter => openrouter::chat(routed, api_key, req).await,
        ProviderId::DeepSeek => deepseek::chat(routed, api_key, req).await,
        ProviderId::ZAi => zai::chat(routed, api_key, req).await,
        ProviderId::ZAiAnthropic => zai_anthropic::chat(routed, api_key, req).await,
    }
}

pub async fn dispatch_stream(
    kind: ProviderKind,
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<ReceiverStream<StreamChunk>> {
    match kind {
        ProviderId::Anthropic => anthropic::stream(routed, api_key, req).await,
        ProviderId::OpenAi => openai::stream(routed, api_key, req).await,
        ProviderId::OpenRouter => openrouter::stream(routed, api_key, req).await,
        ProviderId::DeepSeek => deepseek::stream(routed, api_key, req).await,
        ProviderId::ZAi => zai::stream(routed, api_key, req).await,
        ProviderId::ZAiAnthropic => zai_anthropic::stream(routed, api_key, req).await,
    }
}
