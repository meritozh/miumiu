//! Composition-layer service keys.
//!
//! Phase 7c: every service key and service bundle now lives in its owning
//! `plugin-*` crate. This module only re-exports them so root call sites keep
//! the `crate::composition::services::*` paths.

/// Re-exported from `plugin-agents` so call sites keep the `services::SUBAGENTS` /
/// `services::AGENTS` paths.
pub use plugin_agents::{AGENTS, SUBAGENTS};
/// Re-exported from `plugin-config` so call sites keep the
/// `services::CONFIG` / `services::PATHS` paths.
pub use plugin_config::{CONFIG, PATHS};
/// Re-exported from `plugin-context` so call sites keep the `services::CONTEXT` path.
pub use plugin_context::CONTEXT;
#[cfg(feature = "feature-skills")]
pub use plugin_extensions::SKILLS;
/// Re-exported from `plugin-extensions` so call sites keep the
/// `services::EXTENSIONS` / `services::ExtensionCatalog` paths, and (gated)
/// `services::SKILLS`.
pub use plugin_extensions::{ExtensionCatalog, EXTENSIONS};
/// Re-exported from `plugin-feature-mcp` so call sites keep the
/// `services::MCP` / `services::McpRuntimeServices` paths.
pub use plugin_feature_mcp::{McpRuntimeServices, MCP};
/// Re-exported from `plugin-feature-memory` so call sites keep the
/// `services::MEMORY` / `services::MemoryRuntimeServices` paths.
pub use plugin_feature_memory::{MemoryRuntimeServices, MEMORY};
/// Re-exported from `plugin-feature-workflow` so call sites keep the
/// `services::WORKFLOWS` path.
pub use plugin_feature_workflow::WORKFLOWS;
/// Re-exported from `plugin-graph` so call sites keep the
/// `services::GRAPH_RUNTIME` / `services::GraphRuntimeServices` paths.
pub use plugin_graph::{GraphRuntimeServices, GRAPH_RUNTIME};
/// Re-exported from `plugin-llm` so call sites keep the `services::LLM_*` paths.
pub use plugin_llm::{LLM_ADAPTERS, LLM_REGISTRY, LLM_ROUTER};
/// Re-exported from `plugin-metrics` so call sites keep the `services::METRICS` path.
pub use plugin_metrics::METRICS;
/// Re-exported from `plugin-prompts` so call sites keep the `services::PROMPTS` path.
pub use plugin_prompts::PROMPTS;
/// Re-exported from `plugin-runs` so call sites keep the `services::RUNS` path.
pub use plugin_runs::RUNS;
/// Re-exported from `plugin-sandbox` so call sites keep the `services::SANDBOX` path.
pub use plugin_sandbox::SANDBOX;
/// Re-exported from `plugin-sessions` so call sites keep the `services::SESSIONS` path.
pub use plugin_sessions::SESSIONS;
/// Re-exported from `plugin-store` so call sites keep the `services::STORE` path.
pub use plugin_store::STORE;
/// Re-exported from `plugin-tasks` so call sites keep the `services::TASKS` path.
pub use plugin_tasks::TASKS;
/// Re-exported from `plugin-tools` so call sites keep the `services::TOOLS` path.
pub use plugin_tools::TOOLS;
