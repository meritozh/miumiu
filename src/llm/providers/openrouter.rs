//! OpenRouter provider wrapper. OpenAI-compatible `/v1/chat/completions` with
//! the OpenRouter base URL as default.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;

use crate::llm::providers::agent_loop::{run_agent_with_model, AgentRunOutput, AgentRunParams};
use crate::llm::providers::convert::chat_request_to_rig;
use crate::llm::providers::helpers::run_chat;
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest};

const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<openai::CompletionsClient> {
    let base = routed
        .provider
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
    routed: &RoutedModel<'_>,
    api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let client = build_client(routed, api_key)?;
    let model = client.completion_model(&routed.route.model);
    let rig_req = chat_request_to_rig(&req, &routed.route.model)?;
    run_chat(model, rig_req, routed.model.info.limit.output).await
}

pub async fn run_agent(
    routed: &RoutedModel<'_>,
    api_key: &str,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    let client = build_client(routed, api_key)?;
    let model = client.completion_model(&routed.route.model);
    run_agent_with_model(model, params).await
}
