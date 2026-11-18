use std::collections::BTreeMap;
use std::sync::Arc;

use nucleus_core::ServiceKey;

use crate::agent::factory::AgentFactory;
use crate::agent::prompt::PromptRuntime;
use crate::llm::providers::LlmAdapterRegistry;
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
use crate::mcp::bridge::McpToolBridge;
use crate::mcp::client::{McpClientManager, McpServerConfig};
use crate::memory::system::{AssistantMemory, OperatorMemoryHandle, RuntimeMemoryHandle};
#[cfg(test)]
use crate::plugins::AgentPlugin;
use crate::runtime::chat_runtime::SessionRuntime;
use crate::runtime::context::ContextCoordinator;
use crate::runtime::graph::GraphEngine;
#[cfg(feature = "feature-workflow")]
use crate::runtime::graph::GraphRecoveryReport;
use crate::runtime::store::RuntimeStore;
use crate::skills::SkillPackage;
use crate::tools::registry::ToolRegistry;
use crate::workflow::WorkflowRunner;

pub use plugin_config::{CONFIG, PATHS};
pub const STORE: ServiceKey<RuntimeStore> = ServiceKey::new("miumiu/runtime-store");
pub const CONTEXT: ServiceKey<ContextCoordinator> = ServiceKey::new("miumiu/context");
pub const LLM_REGISTRY: ServiceKey<LlmRegistry> = ServiceKey::new("miumiu/llm-registry");
pub const LLM_ADAPTERS: ServiceKey<LlmAdapterRegistry> = ServiceKey::new("miumiu/llm-adapters");
pub const LLM_ROUTER: ServiceKey<LlmRouter> = ServiceKey::new("miumiu/llm-router");
pub use plugin_sandbox::SANDBOX;
pub const TOOLS: ServiceKey<ToolRegistry> = ServiceKey::new("miumiu/tool-runtime");
pub use plugin_metrics::METRICS;
pub(crate) const MEMORY: ServiceKey<MemoryRuntimeServices> = ServiceKey::new("miumiu/memory");
pub use plugin_agents::SUBAGENTS;
pub use plugin_runs::RUNS;
pub const AGENTS: ServiceKey<AgentFactory> = ServiceKey::new("miumiu/agents");
pub const PROMPTS: ServiceKey<PromptRuntime> = ServiceKey::new("miumiu/prompts");
pub use plugin_tasks::TASKS;
pub const SKILLS: ServiceKey<Vec<SkillPackage>> = ServiceKey::new("miumiu/skills");
pub const WORKFLOWS: ServiceKey<WorkflowRunner> = ServiceKey::new("miumiu/workflows");
pub const HARNESS: ServiceKey<crate::harness::AttemptCoordinator> =
    ServiceKey::new("miumiu/harness");
pub const SESSIONS: ServiceKey<SessionRuntime> = ServiceKey::new("miumiu/sessions");

pub(crate) struct MemoryRuntimeServices {
    pub memory: Arc<AssistantMemory>,
    pub runtime: RuntimeMemoryHandle,
    pub operator: OperatorMemoryHandle,
    pub wakeup_tx: tokio::sync::mpsc::Sender<()>,
}

pub(crate) struct GraphRuntimeServices {
    pub engine: Arc<GraphEngine>,
    #[cfg(feature = "feature-workflow")]
    pub recovery: GraphRecoveryReport,
}

pub(crate) const GRAPH_RUNTIME: ServiceKey<GraphRuntimeServices> =
    ServiceKey::new("miumiu/graph-runtime");

pub(crate) struct ExtensionCatalog {
    #[cfg(test)]
    pub packages: Vec<AgentPlugin>,
    #[cfg(feature = "feature-skills")]
    pub skills: Vec<SkillPackage>,
    #[cfg(feature = "feature-mcp")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

pub(crate) const EXTENSIONS: ServiceKey<ExtensionCatalog> = ServiceKey::new("miumiu/extensions");

pub(crate) struct McpRuntimeServices {
    pub manager: Arc<McpClientManager>,
    pub plugin_servers: Arc<BTreeMap<String, McpServerConfig>>,
    pub bridge: Arc<McpToolBridge>,
}

pub(crate) const MCP: ServiceKey<McpRuntimeServices> = ServiceKey::new("miumiu/mcp");

pub(crate) struct WorkRuntimeServices {
    pub intake: Arc<crate::work::intake::WorkIntake>,
    pub runtime: Arc<crate::work::WorkRuntime>,
    pub driver: Arc<crate::work::driver::WorkDriver>,
}
pub(crate) const WORK: ServiceKey<WorkRuntimeServices> = ServiceKey::new("miumiu/work");
