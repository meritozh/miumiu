//! Provider dispatch.
//!
//! The `LlmAdapter` trait, `LlmAdapterRegistry`, and the shared loop/helpers/
//! convert modules live in the `plugin-llm` crate (Phase 3a). Each concrete
//! provider's chat/run_agent implementation now lives in its own
//! `plugin-provider-*` crate and exposes an adapter struct, re-exported here so
//! existing `crate::llm::providers::<Provider>Adapter` paths keep working.

pub mod agent_loop;
pub mod convert;
pub mod helpers;

use std::sync::Arc;

#[cfg(test)]
use miumiu_contracts::llm::ProviderId;

// The adapter trait and generation-RAII registry now live in `plugin-llm`.
pub use plugin_llm::{LlmAdapter, LlmAdapterRegistration, LlmAdapterRegistry};

// Per-provider adapter structs, re-exported from their own crates.
#[cfg(feature = "provider-anthropic")]
pub use plugin_provider_anthropic::AnthropicAdapter;
#[cfg(feature = "provider-codex")]
pub use plugin_provider_codex::CodexAdapter;
#[cfg(feature = "provider-custom")]
pub use plugin_provider_custom::CustomAdapter;
#[cfg(feature = "provider-deepseek")]
pub use plugin_provider_deepseek::DeepSeekAdapter;
#[cfg(feature = "provider-openai")]
pub use plugin_provider_openai::OpenAiAdapter;
#[cfg(feature = "provider-openrouter")]
pub use plugin_provider_openrouter::OpenRouterAdapter;
#[cfg(feature = "provider-zai")]
pub use plugin_provider_zai::ZAiAdapter;

pub fn builtin_adapters() -> Vec<Arc<dyn LlmAdapter>> {
    vec![
        #[cfg(feature = "provider-codex")]
        Arc::new(CodexAdapter),
        #[cfg(feature = "provider-anthropic")]
        Arc::new(AnthropicAdapter),
        #[cfg(feature = "provider-openai")]
        Arc::new(OpenAiAdapter),
        #[cfg(feature = "provider-openrouter")]
        Arc::new(OpenRouterAdapter),
        #[cfg(feature = "provider-deepseek")]
        Arc::new(DeepSeekAdapter),
        #[cfg(feature = "provider-zai")]
        Arc::new(ZAiAdapter),
        #[cfg(feature = "provider-custom")]
        Arc::new(CustomAdapter),
    ]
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
