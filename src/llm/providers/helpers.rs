//! Provider-agnostic helper that runs a rig `CompletionModel` for the
//! single-shot `chat` path (MemoryDream/MemoryLawyer) and converts the response
//! into our internal `AssistantMessage`. The multi-turn agent path lives in
//! [`crate::llm::providers::agent_loop`].

use anyhow::Result;
use rig_core::completion::{
    AssistantContent as RigAssistantContent, CompletionModel, CompletionRequest,
};

use crate::llm::types::{AssistantMessage, StopReason, ToolCall};
use rig_core::OneOrMany;

/// Threshold (0.0–1.0) of output tokens vs model limit at which we consider
/// the response likely truncated (`StopReason::Length`).
const LENGTH_THRESHOLD_RATIO: f64 = 0.95;

/// Run a non-streaming completion against `model` and convert the response.
/// `model_output_limit` is the model's max output tokens (from catalog), used
/// to detect `StopReason::Length` (truncation).
pub async fn run_chat<M: CompletionModel>(
    model: M,
    request: CompletionRequest,
    model_output_limit: u32,
) -> Result<AssistantMessage> {
    let response = model.completion(request).await?;
    let output_tokens = response.usage.output_tokens;
    let mut msg = aggregate_to_assistant_message(&response.choice);
    msg.usage = (response.usage.total_tokens > 0).then_some(crate::agent::types::TokenUsage {
        input_tokens: response.usage.input_tokens,
        output_tokens: response.usage.output_tokens,
        total_tokens: response.usage.total_tokens,
    });
    // Override stop_reason with Length detection if the model hit its limit.
    if msg.stop_reason == StopReason::Stop && is_likely_truncated(output_tokens, model_output_limit)
    {
        msg.stop_reason = StopReason::Length;
    }
    Ok(msg)
}

/// Heuristic: did the response likely hit the max-tokens limit?
pub fn is_likely_truncated(output_tokens: u64, model_output_limit: u32) -> bool {
    if model_output_limit == 0 {
        return false;
    }
    output_tokens as f64 >= model_output_limit as f64 * LENGTH_THRESHOLD_RATIO
}

/// Read rig's aggregated assistant `choice` and project it onto our
/// `AssistantMessage`. Tool calls land in `tool_calls`; any text blocks are
/// concatenated into `content`.
pub fn aggregate_to_assistant_message(choice: &OneOrMany<RigAssistantContent>) -> AssistantMessage {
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
        usage: None,
        content,
        tool_calls,
        stop_reason,
    }
}
