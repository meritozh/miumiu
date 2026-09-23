//! ChatGPT-subscription provider using Rig's direct Responses transport.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::chatgpt;

use miumiu_contracts::codex::credentials;
use miumiu_contracts::llm::{AssistantMessage, ChatRequest};
use plugin_llm::agent_loop::{run_agent_with_model, AgentRunOutput, AgentRunParams};
use plugin_llm::convert::chat_request_to_rig;
use plugin_llm::helpers::run_chat;
use plugin_llm::RoutedModel;

fn build_client(routed: &RoutedModel<'_>) -> Result<chatgpt::Client> {
    let credentials = credentials()?;
    let access_token = credentials.access_token().to_string();
    let account_id = credentials.account_id().map(str::to_owned);
    let mut builder = chatgpt::Client::builder()
        .api_key(chatgpt::ChatGPTAuth::AccessToken {
            access_token,
            account_id,
        })
        .default_instructions("")
        .originator("miumiu")
        .user_agent(format!("miumiu/{}", env!("CARGO_PKG_VERSION")));
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build Codex Responses client: {error}"))
}

pub async fn chat(
    routed: &RoutedModel<'_>,
    _api_key: &str,
    req: ChatRequest,
) -> Result<AssistantMessage> {
    let client = build_client(routed)?;
    let model = client.completion_model(&routed.route.model);
    let rig_req = chat_request_to_rig(&req, &routed.route.model)?;
    run_chat(model, rig_req, routed.model.info.limit.output).await
}

pub async fn run_agent(
    routed: &RoutedModel<'_>,
    _api_key: &str,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    let client = build_client(routed)?;
    let model = client.completion_model(&routed.route.model);
    run_agent_with_model(model, params).await
}

use plugin_llm::LlmAdapter;

/// Adapter wrapper so the registry can dispatch to this provider.
pub struct CodexAdapter;

#[async_trait::async_trait]
impl LlmAdapter for CodexAdapter {
    fn provider(&self) -> miumiu_contracts::llm::ProviderId {
        miumiu_contracts::llm::ProviderId::Codex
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
