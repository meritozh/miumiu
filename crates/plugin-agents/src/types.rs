use std::fmt;
use std::sync::Arc;

use miumiu_contracts::llm::AgentRunBudget;
use miumiu_core::{FeatureScopeId, FeatureSnapshot};
use plugin_llm::ShadowIterationSink;

#[derive(Clone)]
pub struct AgentConfig {
    pub system_prompt: String,
    pub run_budget: AgentRunBudget,
    /// Soft cap on estimated tokens in the conversation history before old
    /// messages are trimmed. `None` falls back to message-count trimming only.
    /// Estimation uses a simple 4-chars-per-token heuristic.
    pub max_context_tokens: Option<usize>,
    /// Process-local feature scope used to resolve this agent's capabilities.
    pub feature_scope: FeatureScopeId,
    /// Immutable durable identity of the feature set used by this agent.
    pub feature_snapshot: Arc<FeatureSnapshot>,
    /// Production shadow-iteration sink (side-channel metadata recording).
    /// `None` in tests / when the bundle does not mount the shadow service.
    pub shadow_sink: Option<Arc<dyn ShadowIterationSink>>,
    /// Master switch for the shadow side-channel. Even when `true`, it records
    /// metadata only and never alters the production request.
    pub shadow_planner_enabled: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            run_budget: AgentRunBudget::default(),
            max_context_tokens: None,
            feature_scope: FeatureScopeId::GLOBAL,
            feature_snapshot: Arc::new(FeatureSnapshot::default()),
            shadow_sink: None,
            shadow_planner_enabled: false,
        }
    }
}

impl fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentConfig")
            .field("system_prompt", &self.system_prompt)
            .field("run_budget", &self.run_budget)
            .field("max_context_tokens", &self.max_context_tokens)
            .field("feature_scope", &self.feature_scope)
            .field("feature_snapshot", &self.feature_snapshot)
            .field("shadow_planner_enabled", &self.shadow_planner_enabled)
            .field(
                "shadow_sink",
                &self.shadow_sink.as_ref().map(|_| "<dyn sink>"),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::{AgentEvent, TokenUsage};

    #[test]
    fn agent_config_default_has_no_iteration_budget() {
        let cfg = AgentConfig::default();
        assert!(cfg.run_budget.max_model_iterations.is_none());
        assert!(cfg.run_budget.max_total_tokens.is_none());
        assert!(cfg.run_budget.max_duration.is_none());
        assert!(cfg.system_prompt.is_empty());
    }
    #[test]
    fn legacy_iteration_ceiling_can_be_requested_explicitly() {
        use std::num::NonZeroUsize;
        let config = AgentConfig {
            run_budget: AgentRunBudget {
                max_model_iterations: NonZeroUsize::new(10),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            config
                .run_budget
                .max_model_iterations
                .map(NonZeroUsize::get),
            Some(10)
        );
        assert!(config.system_prompt.is_empty());
    }

    #[test]
    fn events_keep_the_persisted_kind_tag_including_progress() {
        let old = serde_json::json!({"kind":"text_delta", "delta":"saved text"});
        let event: AgentEvent = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(event).unwrap(), old);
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
            AgentEvent::Progress {
                epoch: 2,
                model_iterations: 33,
                ..
            }
        ));
    }
}
