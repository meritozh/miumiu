//! z.ai OpenAI-compatible provider wrapper.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::zai;
use std::time::Duration;

use miumiu_contracts::llm::{AssistantMessage, ChatRequest, ProviderId};
use plugin_llm::agent_loop::{run_agent_with_model, AgentRunOutput, AgentRunParams};
use plugin_llm::convert::chat_request_to_rig;
use plugin_llm::helpers::run_chat;
use plugin_llm::{LlmAdapter, RoutedModel};

fn build_client(routed: &RoutedModel<'_>, api_key: &str) -> Result<zai::Client> {
    let http_client = rig_core::http_client::ReqwestClient::builder()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    let mut builder = zai::Client::builder()
        .api_key(api_key)
        .http_client(http_client);
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|e| anyhow::anyhow!("failed to build z.ai client: {e}"))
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

pub struct ZAiAdapter;

#[async_trait::async_trait]
impl LlmAdapter for ZAiAdapter {
    fn provider(&self) -> ProviderId {
        ProviderId::ZAi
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
