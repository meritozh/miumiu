use std::sync::Arc;

pub use miumiu_contracts::agent_event::AgentEvent;
pub use miumiu_contracts::llm::{AgentTool, TokenUsage};

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub(crate) execution: Option<crate::runtime::execution::ExecutionHandle>,
    pub system_prompt: String,
    pub run_budget: AgentRunBudget,
    /// Process-local feature scope used to resolve this agent's capabilities.
    pub feature_scope: crate::features::FeatureScopeId,
    /// Immutable durable identity of the feature set used by this agent.
    pub feature_snapshot: Arc<crate::features::FeatureSnapshot>,
    /// The daemon sandbox whose policy (limits, protected directories) workspace tools
    /// rebound to another root keep. `None` only in tests and workspace-free agents.
    pub workspace_policy: Option<Arc<crate::tools::sandbox::Sandbox>>,
}

pub use miumiu_contracts::llm::AgentRunBudget;

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            execution: None,
            system_prompt: String::new(),
            run_budget: AgentRunBudget::default(),
            feature_scope: crate::features::FeatureScopeId::GLOBAL,
            feature_snapshot: Arc::new(crate::features::FeatureSnapshot::default()),
            workspace_policy: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_and_progress_event_round_trip() {
        let cfg = AgentConfig::default();
        assert!(cfg.run_budget.max_model_iterations.is_none());
        assert!(cfg.run_budget.max_total_tokens.is_none());
        assert!(cfg.run_budget.max_duration.is_none());
        assert!(cfg.system_prompt.is_empty());

        let old = serde_json::json!({"kind":"text_delta", "delta":"saved text"});
        assert_eq!(serde_json::to_value(serde_json::from_value::<AgentEvent>(old.clone()).unwrap()).unwrap(), old);
        let progress = AgentEvent::Progress {
            epoch: 2,
            model_iterations: 33,
            compacted_messages: 20,
            usage: TokenUsage::default(),
        };
        let encoded = serde_json::to_value(progress).unwrap();
        assert_eq!(encoded["kind"], "progress");
        assert!(matches!(
            serde_json::from_value::<AgentEvent>(encoded).unwrap(),
            AgentEvent::Progress { epoch: 2, model_iterations: 33, .. }
        ));
    }
}
