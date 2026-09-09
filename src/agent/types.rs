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
    pub system_prompt: String,
    pub max_iterations: usize,
    /// Soft cap on estimated tokens in the conversation history before old
    /// messages are trimmed. `None` falls back to message-count trimming only.
    /// Estimation uses a simple 4-chars-per-token heuristic.
    pub max_context_tokens: Option<usize>,
    /// Agent kind used for tool permission filtering. `Main` agents can use
    /// all tools including `delegate`; `Subagent` agents are blocked from
    /// delegating to prevent infinite recursion.
    pub agent_kind: crate::tools::types::AgentKind,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            max_iterations: 10,
            max_context_tokens: None,
            agent_kind: crate::tools::types::AgentKind::Main,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_config_default_uses_max_iterations_10() {
        let cfg = AgentConfig::default();
        assert_eq!(cfg.max_iterations, 10);
        assert!(cfg.system_prompt.is_empty());
    }
}
