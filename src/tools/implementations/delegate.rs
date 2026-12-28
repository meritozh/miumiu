//! The model-facing child request is independent of its execution path.
use miumiu_core::{
    session::ToolDefinition,
    tool::{ApprovalClass, ToolEffectContract},
};
use serde_json::json;

pub(crate) fn effect() -> ToolEffectContract {
    ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Child)
}

pub(crate) fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "delegate".into(),
        description: "Hand one focused task to a sub-agent and get its answer. \
            Use this for research, code exploration, or a second opinion. \
            The sub-agent has your tools but cannot delegate, and runs \
            within your mode."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "The specific task for the sub-agent to perform"
                },
                "harness": {
                    "type": "string",
                    "description": "The harness profile to run the sub-agent on; routing chooses when omitted"
                },
                "runtimeMode": {
                    "type": "string",
                    "enum": ["approval-required", "auto-accept-edits", "auto", "full-access"],
                    "description": "The runtime mode to run the sub-agent at, no wider than yours; when omitted, its harness's default within yours"
                },
                "plan": {
                    "type": "boolean",
                    "description": "Have the sub-agent only read"
                }
            },
            "required": ["task"],
            "additionalProperties": false
        }),
    }
}
