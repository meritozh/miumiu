use crate::llm::{StopReason, TokenUsage};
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
        effect_contract: miumiu_core::tool::ToolEffectContract,
        memory_exposure: miumiu_core::tool::MemoryExposureContract,
    },
    ToolEnd {
        tool_name: String,
        tool_call_id: String,
        result: String,
        success: bool,
        outcome: miumiu_core::tool::ToolOutcome,
        error: Option<String>,
    },
    Done {
        stop_reason: StopReason,
        usage: TokenUsage,
    },
    Error {
        message: String,
    },
}
