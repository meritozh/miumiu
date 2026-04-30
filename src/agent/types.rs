use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub enum AgentEvent {
    TextDelta {
        delta: String,
    },
    ToolStart {
        tool_name: String,
        tool_call_id: String,
    },
    ToolEnd {
        tool_name: String,
        tool_call_id: String,
        result: String,
    },
    Done {
        stop_reason: crate::llm::types::StopReason,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct AgentState {
    pub messages: Vec<crate::llm::types::ChatMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentTool {
    pub name: String,
    pub description: String,
    pub parameters_schema: serde_json::Value,
}
