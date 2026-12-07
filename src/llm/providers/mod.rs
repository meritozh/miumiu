pub mod adapter;
pub mod agent_loop;
mod builtin;
pub mod convert;
#[cfg(feature = "provider-custom")]
mod custom;
pub mod helpers;
use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
use crate::llm::registry::RoutedModel;
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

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

pub type LlmAdapterRegistry = adapter::LlmAdapterRegistry<dyn LlmAdapter>;
pub type LlmAdapterRegistration = adapter::LlmAdapterRegistration<dyn LlmAdapter>;
impl adapter::AdapterIdentity for dyn LlmAdapter {
    fn provider_id(&self) -> ProviderId {
        self.provider()
    }
}
#[async_trait]
impl<P> LlmAdapter for P
where
    P: miumiu_contracts::model::ProviderModel,
    P::Model: rig_core::completion::CompletionModel,
    <P::Model as rig_core::completion::CompletionModel>::StreamingResponse: 'static,
    <P::Model as rig_core::completion::CompletionModel>::Response: 'static,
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
        let mut rig_request = convert::chat_request_to_rig(&request, &routed.route.model)?;
        if rig_request.additional_params.is_none() {
            rig_request.additional_params = miumiu_contracts::llm::reasoning_additional_params(
                routed.provider.id,
                &routed.model.info,
                request.reasoning_effort.or(routed.route.reasoning_effort),
            );
        }
        helpers::run_chat(model, rig_request, routed.model.info.limit.output).await
    }
    async fn run_agent(
        &self,
        routed: &RoutedModel,
        key: &str,
        mut params: AgentRunParams,
        driver: &dyn miumiu_contracts::agent_loop::AgentLoop,
    ) -> Result<AgentRunOutput> {
        use tracing::Instrument;
        if params.additional_params.is_none() {
            params.additional_params = miumiu_contracts::llm::reasoning_additional_params(
                routed.provider.id,
                &routed.model.info,
                routed.route.reasoning_effort,
            );
        }
        let span = model_run_span(
            P::ID.as_route_name(),
            &routed.route.model,
            params.run_context.as_ref().map(|r| r.run_id.as_str()),
            params.run_context.as_ref().map(|r| r.thread_id.as_str()),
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
    ($(($feature:literal, $name:literal, $module:ident, $adapter:ident)),+ $(,)?) => {
        $(
            #[cfg(feature = $feature)]
            pub use $module::$adapter;
        )+
        pub const PROVIDERS: &[ProviderSpec] = &[
            $(
                #[cfg(feature = $feature)]
                ProviderSpec {
                    id: <$adapter as miumiu_contracts::model::ProviderModel>::ID,
                    name: concat!("miumiu.provider.", $name),
                    adapter: || Arc::new($adapter),
                },
            )+
        ];
        pub const COMPILED_PROVIDERS: &[ProviderId] = &[
            $(
                #[cfg(feature = $feature)]
                <$adapter as miumiu_contracts::model::ProviderModel>::ID,
            )+
        ];
    }
}

provider_table!(
    ("provider-codex", "codex", builtin, CodexAdapter),
    (
        "provider-anthropic",
        "anthropic",
        builtin,
        AnthropicAdapter
    ),
    ("provider-openai", "openai", builtin, OpenAiAdapter),
    (
        "provider-openrouter",
        "openrouter",
        builtin,
        OpenRouterAdapter
    ),
    ("provider-deepseek", "deepseek", builtin, DeepSeekAdapter),
    ("provider-zai", "zai", builtin, ZAiAdapter),
    (
        "provider-zai-anthropic",
        "zai-anthropic",
        builtin,
        ZAiAnthropicAdapter
    ),
    ("provider-custom", "custom", custom, CustomAdapter),
);

pub fn builtin_adapters() -> Vec<Arc<dyn LlmAdapter>> {
    PROVIDERS.iter().map(|spec| (spec.adapter)()).collect()
}

#[cfg(all(test, feature = "provider-openrouter"))]
mod tests {
    use super::*;

    #[test]
    fn stale_registration_cannot_remove_replacement() {
        let registry = LlmAdapterRegistry::new();
        let old = registry.register(Arc::new(OpenRouterAdapter)).unwrap();
        let replacement = registry.replace(Arc::new(OpenRouterAdapter));

        drop(old);
        assert!(registry.contains(ProviderId::OpenRouter));

        drop(replacement);
        assert!(!registry.contains(ProviderId::OpenRouter));
    }
}
