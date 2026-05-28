//! Provider-agnostic helpers that run a rig `CompletionModel` and convert its
//! results into our internal `AssistantMessage` / `ReceiverStream<StreamChunk>`
//! shapes.
//!
//! Each provider module is a thin wrapper that constructs a rig client, picks
//! the model, builds the rig request via [`crate::llm::providers::convert`],
//! and calls one of [`run_chat`] / [`run_stream`].

use anyhow::Result;
use rig_core::completion::{
    AssistantContent as RigAssistantContent, CompletionModel, CompletionRequest,
};
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::providers::stream::rig_stream_to_chunks;
use crate::llm::types::{AssistantMessage, StopReason, StreamChunk, ToolCall};
use rig_core::OneOrMany;

/// Run a non-streaming completion against `model` and convert the response.
pub async fn run_chat<M: CompletionModel>(
    model: M,
    request: CompletionRequest,
) -> Result<AssistantMessage> {
    let response = model.completion(request).await?;
    Ok(aggregate_to_assistant_message(&response.choice))
}

/// Run a streaming completion against `model` and adapt the rig stream.
pub async fn run_stream<M: CompletionModel + 'static>(
    model: M,
    request: CompletionRequest,
) -> Result<ReceiverStream<StreamChunk>>
where
    M::StreamingResponse: Send + Sync + 'static,
{
    let stream = model.stream(request).await?;
    Ok(rig_stream_to_chunks(stream))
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
