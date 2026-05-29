//! Provider-agnostic helper that runs a rig `CompletionModel` for the
//! single-shot `chat` path (memory judge/extract) and converts the response
//! into our internal `AssistantMessage`. The multi-turn agent path lives in
//! [`crate::llm::providers::agent_loop`].

use anyhow::Result;
use rig_core::completion::{
    AssistantContent as RigAssistantContent, CompletionModel, CompletionRequest,
};

use crate::llm::types::{AssistantMessage, StopReason, ToolCall};
use rig_core::OneOrMany;

/// Run a non-streaming completion against `model` and convert the response.
pub async fn run_chat<M: CompletionModel>(
    model: M,
    request: CompletionRequest,
) -> Result<AssistantMessage> {
    let response = model.completion(request).await?;
    Ok(aggregate_to_assistant_message(&response.choice))
}

/// Read rig's aggregated assistant `choice` and project it onto our
/// `AssistantMessage`. Tool calls land in `tool_calls`; any text blocks are
/// concatenated into `content`.
pub fn aggregate_to_assistant_message(
    choice: &OneOrMany<RigAssistantContent>,
) -> AssistantMessage {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for item in choice.iter() {
        match item {
            RigAssistantContent::Text(t) => text.push_str(&t.text),
            RigAssistantContent::ToolCall(tc) => tool_calls.push(ToolCall {
                id: tc.id.clone(),
                name: tc.function.name.clone(),
                arguments: tc.function.arguments.clone(),
            }),
            RigAssistantContent::Reasoning(_) | RigAssistantContent::Image(_) => {}
        }
    }

    let content = if text.is_empty() { None } else { Some(text) };
    let stop_reason = if !tool_calls.is_empty() {
        StopReason::ToolCalls
    } else {
        StopReason::Stop
    };

    AssistantMessage {
        content,
        tool_calls,
        stop_reason,
    }
}
