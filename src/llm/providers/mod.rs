pub mod agent_loop;
pub mod anthropic;
#[cfg(test)]
pub mod mock;
pub mod openai_responses;
pub(crate) mod sse;
use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId};
use anyhow::Result;
use async_trait::async_trait;
use miumiu_contracts::model::{ModelClient, ModelRequest, ProviderModel};
use std::sync::Arc;

#[cfg(feature = "provider-anthropic")]
pub struct AnthropicAdapter;
#[cfg(feature = "provider-anthropic")]
impl ProviderModel for AnthropicAdapter {
    const ID: ProviderId = ProviderId::Anthropic;

    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Arc<dyn ModelClient>> {
        let model = anthropic::AnthropicModel::new(
            routed.provider.base_url.as_deref(),
            api_key.to_owned(),
            routed.route.model.clone(),
            routed.provider.session_id.clone(),
        )?;
        Ok(Arc::new(model))
    }
}

#[cfg(feature = "provider-openai")]
const SESSION_ID_ENV: &str = "MIUMIU_CUSTOM_SESSION_ID";

#[cfg(feature = "provider-openai")]
fn resolve_session_id(routed: &RoutedModel) -> Option<String> {
    let from_config = routed
        .provider
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    if from_config.is_some() {
        return from_config;
    }
    std::env::var(SESSION_ID_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(feature = "provider-openai")]
pub struct OpenAiAdapter;
#[cfg(feature = "provider-openai")]
impl ProviderModel for OpenAiAdapter {
    const ID: ProviderId = ProviderId::OpenAi;

    fn model(&self, routed: &RoutedModel, api_key: &str) -> Result<Arc<dyn ModelClient>> {
        let model = openai_responses::OpenAiResponsesModel::openai(
            routed.provider.base_url.as_deref(),
            api_key.to_owned(),
            routed.route.model.clone(),
            resolve_session_id(routed),
        )?;
        Ok(Arc::new(model))
    }
}

#[cfg(feature = "provider-codex")]
pub struct CodexAdapter;
#[cfg(feature = "provider-codex")]
impl ProviderModel for CodexAdapter {
    const ID: ProviderId = ProviderId::Codex;

    fn model(&self, routed: &RoutedModel, _key: &str) -> Result<Arc<dyn ModelClient>> {
        let credentials = plugin_config::codex::credentials()?;
        let model = openai_responses::OpenAiResponsesModel::codex(
            routed.provider.base_url.as_deref(),
            credentials.access_token().to_string(),
            credentials.account_id().map(str::to_owned),
            routed.route.model.clone(),
        )?;
        Ok(Arc::new(model))
    }
}

#[async_trait]
pub trait LlmAdapter: Send + Sync {
    fn provider(&self) -> ProviderId;

    async fn chat(
        &self,
        routed: &RoutedModel,
        api_key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage>;

    async fn run_agent(
        &self,
        routed: &RoutedModel,
        api_key: &str,
        params: AgentRunParams,
        driver: &dyn miumiu_contracts::agent_loop::AgentLoop,
    ) -> Result<AgentRunOutput>;
}
#[async_trait]
impl<P> LlmAdapter for P
where
    P: ProviderModel,
{
    fn provider(&self) -> ProviderId {
        P::ID
    }
    async fn chat(
        &self,
        routed: &RoutedModel,
        key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage> {
        let model = self.model(routed, key)?;
        let model_request = ModelRequest::from_chat_request(&request, routed)?;
        Ok(model.complete(model_request).await?.into_assistant_message())
    }
    async fn run_agent(
        &self,
        routed: &RoutedModel,
        key: &str,
        mut params: AgentRunParams,
        driver: &dyn miumiu_contracts::agent_loop::AgentLoop,
    ) -> Result<AgentRunOutput> {
        use tracing::Instrument;
        if params.model_id.is_empty() {
            params.model_id = routed.route.model.clone();
        }
        params.supports_reasoning = routed.model.info.capabilities.reasoning;
        params.reasoning_effort = params.reasoning_effort.or(routed.route.reasoning_effort);
        let span = model_run_span(
            P::ID.as_route_name(),
            &routed.route.model,
            params.run_context.as_ref().map(|r| r.run_id.as_str()),
            params.run_context.as_ref().map(|r| r.session_id.as_str()),
        );
        agent_loop::run_with_driver(self.model(routed, key)?, params, driver)
            .instrument(span)
            .await
    }
}

fn model_run_span(
    provider_id: &str,
    model_id: &str,
    run_id: Option<&str>,
    session_id: Option<&str>,
) -> tracing::Span {
    tracing::info_span!("model.run", provider_id, model_id, run_id, session_id)
}
/// One compiled provider registration. The same table feeds the Nucleus
/// source, the bundle's mount list, and standalone router construction.
pub struct ProviderSpec {
    pub id: ProviderId,
    pub name: &'static str,
    pub adapter: fn() -> Arc<dyn LlmAdapter>,
}

macro_rules! provider_table {
    ($(($feature:literal, $name:literal, $adapter:ident)),+ $(,)?) => {
        pub const PROVIDERS: &[ProviderSpec] = &[
            $(
                #[cfg(feature = $feature)]
                ProviderSpec {
                    id: <$adapter as ProviderModel>::ID,
                    name: concat!("miumiu.provider.", $name),
                    adapter: || Arc::new($adapter),
                },
            )+
        ];
        pub const COMPILED_PROVIDERS: &[ProviderId] = &[
            $(
                #[cfg(feature = $feature)]
                <$adapter as ProviderModel>::ID,
            )+
        ];
    }
}

provider_table!(
    ("provider-codex", "codex", CodexAdapter),
    ("provider-anthropic", "anthropic", AnthropicAdapter),
    ("provider-openai", "openai", OpenAiAdapter),
);

pub fn builtin_adapters() -> Vec<Arc<dyn LlmAdapter>> {
    PROVIDERS.iter().map(|spec| (spec.adapter)()).collect()
}
