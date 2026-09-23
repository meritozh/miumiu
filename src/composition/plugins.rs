//! Composition-layer nucleus [`Plugin`] catalog.
//!
//! Phase 7c: every Plugin implementation has migrated out of this file into the
//! owning `plugin-*` crate. This module now only re-exports them so root
//! bin targets (`main.rs`, daemon, tui, desktop) and the root bundle builder
//! keep working through `crate::composition::plugins::*`. The downstream
//! `miumiu-bundle` crate consumes these types directly from the plugin crates
//! and no longer depends on this root package.

use std::sync::Arc;

// Core service plugins.
pub use plugin_config::ConfigPlugin;
pub use plugin_context::ContextPlugin;
pub use plugin_extensions::ExtensionCatalogPlugin;
pub use plugin_graph::GraphPlugin;
pub use plugin_metrics::MetricsPlugin;
pub use plugin_prompts::PromptRuntimePlugin;
pub use plugin_runs::RunPlugin;
pub use plugin_sandbox::SandboxPlugin;
pub use plugin_sessions::SessionRuntimePlugin;
pub use plugin_store::StorePlugin;
pub use plugin_tasks::TaskRuntimePlugin;
pub use plugin_tools::ToolRuntimePlugin;

// LLM plugins (Phase 7c: registry + provider registration impls moved to
// `plugin-llm`; root keeps the per-provider assembly constructors below).
pub use plugin_llm::{LlmProviderPlugin, LlmRegistryPlugin, LlmRouterPlugin};

// Subagent / agent runtime.
pub use plugin_agents::{AgentRuntimePlugin, SubagentRuntimePlugin};

// Feature plugins.
pub use plugin_feature_delegate::DelegateFeaturePlugin;
pub use plugin_feature_mcp::McpFeaturePlugin;
pub use plugin_feature_memory::MemoryPlugin;
pub use plugin_feature_shell::ShellFeaturePlugin;
pub use plugin_feature_web::WebFeaturePlugin;
pub use plugin_feature_workflow::WorkflowFeaturePlugin;
pub use plugin_feature_workspace_read::WorkspaceReadFeaturePlugin;
pub use plugin_feature_workspace_write::WorkspaceWriteFeaturePlugin;

#[cfg(feature = "feature-skills")]
pub use plugin_extensions::SkillsFeaturePlugin;

// Re-exported service-key types so root code keeps `services::McpRuntimeServices`.
#[cfg(feature = "feature-skills")]
pub use plugin_extensions::SKILLS;
pub use plugin_feature_mcp::{McpRuntimeServices, MCP};
pub use plugin_feature_workflow::WORKFLOWS;

/// Per-provider assembly constructors. The actual registration impl lives in
/// `plugin_llm::LlmProviderPlugin`; these just bind a provider-crate adapter.
/// (Rust forbids inherent impls on foreign types, so they are free functions.)
#[cfg(feature = "provider-codex")]
pub fn codex_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.codex",
        Arc::new(crate::llm::providers::CodexAdapter),
    )
}

#[cfg(feature = "provider-anthropic")]
pub fn anthropic_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.anthropic",
        Arc::new(crate::llm::providers::AnthropicAdapter),
    )
}

#[cfg(feature = "provider-openai")]
pub fn openai_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.openai",
        Arc::new(crate::llm::providers::OpenAiAdapter),
    )
}

#[cfg(feature = "provider-openrouter")]
pub fn openrouter_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.openrouter",
        Arc::new(crate::llm::providers::OpenRouterAdapter),
    )
}

#[cfg(feature = "provider-deepseek")]
pub fn deepseek_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.deepseek",
        Arc::new(crate::llm::providers::DeepSeekAdapter),
    )
}

#[cfg(feature = "provider-zai")]
pub fn zai_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.zai",
        Arc::new(crate::llm::providers::ZAiAdapter),
    )
}

#[cfg(feature = "provider-custom")]
pub fn custom_provider_plugin() -> LlmProviderPlugin {
    LlmProviderPlugin::new(
        "miumiu.provider.custom",
        Arc::new(crate::llm::providers::CustomAdapter),
    )
}

/// Helper shared by root chat runtime to derive the current tool contract
/// snapshot. Thin delegation to `plugin-graph`.
pub(crate) fn tool_contracts(
    registry: &plugin_tools::ToolRegistry,
    features: &miumiu_contracts::features::FeatureSnapshot,
) -> nucleus_core::Result<Vec<plugin_graph::planner::ToolContract>> {
    plugin_graph::graph_plugin::tool_contracts(registry, features)
}
