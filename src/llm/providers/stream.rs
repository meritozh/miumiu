//! Convert a rig `StreamingCompletionResponse` into our internal
//! `ReceiverStream<StreamChunk>`.
//!
//! rig accumulates tool-call argument JSON internally and exposes the fully
//! assembled `OneOrMany<AssistantContent>` as `response.choice` once the
//! stream terminates. We forward text deltas in real time and emit a single
//! `StreamChunk::Completed` from the aggregated choice at the end — exactly
//! the shape the Agent loop in `src/agent/core.rs` already consumes.

use futures::StreamExt;
use rig_core::completion::AssistantContent as RigAssistantContent;
use rig_core::completion::GetTokenUsage;
use rig_core::streaming::{StreamedAssistantContent, StreamingCompletionResponse};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::llm::types::{StopReason, StreamChunk, ToolCall};

/// Adapt a rig streaming response to our `StreamChunk` stream.
///
/// Generic over `R` (the provider's raw response type) because every provider
/// produces a different `StreamingResponse` payload. We only consume the
/// streamed text and the aggregated `choice` at the end, so all we need is
/// the trait bounds rig requires.
pub fn rig_stream_to_chunks<R>(
    mut stream: StreamingCompletionResponse<R>,
) -> ReceiverStream<StreamChunk>
where
    R: Clone
        + Unpin
        + Send
        + Sync
        + Serialize
        + DeserializeOwned
        + GetTokenUsage
        + 'static,
{
    let (tx, rx) = mpsc::channel::<StreamChunk>(256);

    tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamedAssistantContent::Text(t)) => {
                    if tx.send(StreamChunk::TextDelta(t.text)).await.is_err() {
                        return;
                    }
                }
                // ToolCallDelta carries partial JSON args; rig already
                // accumulates these into the final `choice`. Ignore the delta
                // events — we read the assembled tool calls below.
                Ok(StreamedAssistantContent::ToolCallDelta { .. }) => {}
                // Complete tool calls also accumulate into `choice`; nothing
                // to surface mid-stream.
                Ok(StreamedAssistantContent::ToolCall { .. }) => {}
                // Reasoning blocks are not yet surfaced to the Agent loop or
                // TUI. Skip silently in phase 1; phase 2 can add an
                // `AgentEvent::Reasoning` if we want it.
                Ok(StreamedAssistantContent::Reasoning(_))
                | Ok(StreamedAssistantContent::ReasoningDelta { .. }) => {}
                // The final provider response is captured into
                // `stream.response`; we read it below for stop-reason inference
                // if needed.
                Ok(StreamedAssistantContent::Final(_)) => {}
                Err(err) => {
                    let _ = tx.send(StreamChunk::Error(err.to_string())).await;
                    return;
                }
            }
        }

        // Stream terminated. rig populates `stream.choice` with the aggregated
        // assistant message (text fully joined, tool calls with parsed JSON
        // arguments). Pull tool calls out and infer a stop reason.
        let (tool_calls, has_text) = aggregate_choice(&stream);
        let stop_reason = derive_stop_reason(&tool_calls, has_text);

        let _ = tx
            .send(StreamChunk::Completed {
                tool_calls,
                stop_reason,
            })
            .await;
    });

    ReceiverStream::new(rx)
}

fn aggregate_choice<R>(
    stream: &StreamingCompletionResponse<R>,
) -> (Vec<ToolCall>, bool)
where
    R: Clone + Unpin + GetTokenUsage,
{
    let mut tool_calls = Vec::new();
    let mut has_text = false;
    for item in stream.choice.iter() {
        match item {
            RigAssistantContent::ToolCall(tc) => {
                tool_calls.push(ToolCall {
                    id: tc.id.clone(),
                    name: tc.function.name.clone(),
                    arguments: tc.function.arguments.clone(),
                });
            }
            RigAssistantContent::Text(t) => {
                if !t.text.is_empty() {
                    has_text = true;
                }
            }
            RigAssistantContent::Reasoning(_) | RigAssistantContent::Image(_) => {}
        }
    }
    (tool_calls, has_text)
}

/// Pick the closest match in our `StopReason` enum given what we can see in
/// the aggregated `choice`. rig hides the provider-native finish reason
/// behind `R: GetTokenUsage` per provider, so `Length` / `ContentFilter`
/// distinction is not recoverable here. Surfacing those again would require
/// a per-provider downcast — out of scope for phase 1.
fn derive_stop_reason(tool_calls: &[ToolCall], _has_text: bool) -> StopReason {
    if !tool_calls.is_empty() {
        StopReason::ToolCalls
    } else {
        StopReason::Stop
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_stop_reason_picks_tool_calls_when_present() {
        let tc = vec![ToolCall {
            id: "x".into(),
            name: "y".into(),
            arguments: serde_json::json!({}),
        }];
        assert_eq!(derive_stop_reason(&tc, true), StopReason::ToolCalls);
    }

    #[test]
    fn derive_stop_reason_falls_back_to_stop() {
        assert_eq!(derive_stop_reason(&[], true), StopReason::Stop);
        assert_eq!(derive_stop_reason(&[], false), StopReason::Stop);
    }
}
