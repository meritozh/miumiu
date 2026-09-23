//! OpenRouter provider wrapper. OpenAI-compatible `/v1/chat/completions` with
//! the OpenRouter base URL as default.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::openai;

use miumiu_contracts::llm::{AssistantMessage, ChatRequest, ProviderId};
use plugin_llm::agent_loop::{run_agent_with_model, AgentRunOutput, AgentRunParams};
use plugin_llm::convert::chat_request_to_rig;
use plugin_llm::helpers::run_chat;
use plugin_llm::{LlmAdapter, RoutedModel};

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

pub struct OpenRouterAdapter;

#[async_trait::async_trait]
impl LlmAdapter for OpenRouterAdapter {
    fn provider(&self) -> ProviderId {
        ProviderId::OpenRouter
    }

    async fn chat(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage> {
        chat(routed, api_key, request).await
    }

    async fn run_agent(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        params: AgentRunParams,
    ) -> Result<AgentRunOutput> {
        run_agent(routed, api_key, params).await
    }
}
