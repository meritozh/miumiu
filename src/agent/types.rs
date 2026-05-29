use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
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
    ToolStart {
        tool_name: String,
        tool_call_id: String,
        arguments: serde_json::Value,
    },
    ToolEnd {
        tool_name: String,
        tool_call_id: String,
        result: String,
        success: bool,
        error: Option<String>,
    },
    Done {
        stop_reason: crate::llm::types::StopReason,
    },
    Error {
        message: String,
    },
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
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system_prompt: String::new(),
            max_iterations: 10,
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
