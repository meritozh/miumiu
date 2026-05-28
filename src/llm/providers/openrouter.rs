//! OpenRouter provider wrapper. OpenRouter exposes an OpenAI-compatible
//! `/v1/chat/completions` endpoint, so we reuse rig's `openai::CompletionsClient`
//! with the OpenRouter base URL as the default. Users can still override
//! `base_url` from config.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::config::ResolvedRoute;
use crate::llm::providers::convert::chat_request_to_rig;
use crate::llm::providers::helpers::{run_chat, run_stream};
use crate::llm::types::{AssistantMessage, ChatRequest, StreamChunk};

const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

fn build_client(resolved: &ResolvedRoute, api_key: &str) -> Result<openai::CompletionsClient> {
    let base = resolved
        .provider_config
        .base_url
        .as_deref()
        .unwrap_or(OPENROUTER_DEFAULT_BASE_URL);
    openai::CompletionsClient::builder()
        .api_key(api_key)
        .base_url(base)
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build OpenRouter client: {e}"))
}

pub async fn chat(
    resolved: &ResolvedRoute,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let client = build_client(resolved, api_key)?;
    let model = client.completion_model(&resolved.route.model);
    let rig_req = chat_request_to_rig(&req, &resolved.route.model)?;
    run_chat(model, rig_req).await
}

pub async fn stream(
    resolved: &ResolvedRoute,
    api_key: &str,
    req: ChatRequest,
) -> Result<ReceiverStream<StreamChunk>> {
    let client = build_client(resolved, api_key)?;
    let model = client.completion_model(&resolved.route.model);
    let rig_req = chat_request_to_rig(&req, &resolved.route.model)?;
    run_stream(model, rig_req).await
}
