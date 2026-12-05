pub mod agent_loop;
pub mod convert;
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
        routed: &RoutedModel<'_>,
        api_key: &str,
        request: ChatRequest,
    ) -> Result<AssistantMessage>;

    async fn run_agent(
        &self,
        routed: &RoutedModel<'_>,
        api_key: &str,
        params: AgentRunParams,
        driver: &dyn miumiu_contracts::agent_loop::AgentLoop,
    ) -> Result<AgentRunOutput>;
}

pub type LlmAdapterRegistry = plugin_llm::adapter::LlmAdapterRegistry<dyn LlmAdapter>;
pub type LlmAdapterRegistration = plugin_llm::adapter::LlmAdapterRegistration<dyn LlmAdapter>;
impl plugin_llm::adapter::AdapterIdentity for dyn LlmAdapter {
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
        routed: &RoutedModel<'_>,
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
        routed: &RoutedModel<'_>,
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
        let span = plugin_trace::model_run_span(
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
                    id: <$adapter as plugin_llm::ProviderModel>::ID,
                    name: concat!("miumiu.provider.", $name),
                    adapter: || Arc::new($adapter),
                },
            )+
        ];
        pub const COMPILED_PROVIDERS: &[ProviderId] = &[
            $(
                #[cfg(feature = $feature)]
                <$adapter as plugin_llm::ProviderModel>::ID,
            )+
        ];
    }
}

provider_table!(
    (
        "provider-codex",
        "codex",
        plugin_provider_codex,
        CodexAdapter
    ),
    (
        "provider-anthropic",
        "anthropic",
        plugin_provider_anthropic,
        AnthropicAdapter
    ),
    (
        "provider-openai",
        "openai",
        plugin_provider_openai,
        OpenAiAdapter
    ),
    (
        "provider-openrouter",
        "openrouter",
        plugin_provider_openrouter,
        OpenRouterAdapter
    ),
    (
        "provider-deepseek",
        "deepseek",
        plugin_provider_deepseek,
        DeepSeekAdapter
    ),
    ("provider-zai", "zai", plugin_provider_zai, ZAiAdapter),
    (
        "provider-zai-anthropic",
        "zai-anthropic",
        plugin_provider_zai_anthropic,
        ZAiAnthropicAdapter
    ),
    (
        "provider-custom",
        "custom",
        plugin_provider_custom,
        CustomAdapter
    ),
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
