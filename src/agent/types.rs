use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    TextDelta {
        delta: String,
    },
    /// Streamed reasoning/thinking text (providers that emit it). Surfaced so
    /// the TUI can render a thinking indicator; consumers that don't care can
    /// ignore it.
    Reasoning {
        delta: String,
    },
    /// Fired at the start of each model turn (before a completion request).
    TurnStart {
        turn: usize,
    },
    Progress {
        epoch: u64,
        model_iterations: u64,
        compacted_messages: u64,
        usage: TokenUsage,
    },
    ToolStart {
        tool_name: String,
        tool_call_id: String,
        arguments: serde_json::Value,
        effect_contract: crate::tools::types::ToolEffectContract,
        memory_exposure: crate::tools::types::MemoryExposureContract,
    },
    ToolEnd {
        tool_name: String,
        tool_call_id: String,
        result: String,
        success: bool,
        outcome: crate::tools::types::ToolOutcome,
        error: Option<String>,
    },
    Done {
        stop_reason: crate::llm::types::StopReason,
        usage: TokenUsage,
    },
    Error {
        message: String,
    },
}

/// Token usage for one agent turn. Mirrors rig's `Usage` shape closely enough
/// for our display and accounting needs without taking a dependency on its
/// exact type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTool {
    pub name: String,
    pub description: String,
    pub parameters_schema: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub(crate) execution: Option<crate::runtime::execution::ExecutionHandle>,
    pub system_prompt: String,
    pub run_budget: AgentRunBudget,
    /// Soft cap on estimated tokens in the conversation history before old
    /// messages are trimmed. `None` falls back to message-count trimming only.
    /// Estimation uses a simple 4-chars-per-token heuristic.
    pub max_context_tokens: Option<usize>,
    /// Process-local feature scope used to resolve this agent's capabilities.
    pub feature_scope: crate::features::FeatureScopeId,
    /// Immutable durable identity of the feature set used by this agent.
    pub feature_snapshot: Arc<crate::features::FeatureSnapshot>,
}

/// Optional run-level resource ceilings. `None` means that resource does not
/// terminate the run; completion, cancellation, and stall detection still do.
#[derive(Debug, Clone, Default)]
pub struct AgentRunBudget {
    pub max_model_iterations: Option<NonZeroUsize>,
    pub max_total_tokens: Option<NonZeroU64>,
    pub max_duration: Option<Duration>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            execution: None,
            system_prompt: String::new(),
            run_budget: AgentRunBudget::default(),
            max_context_tokens: None,
            feature_scope: crate::features::FeatureScopeId::GLOBAL,
            feature_snapshot: Arc::new(crate::features::FeatureSnapshot::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
