//! Drive rig's multi-turn agent loop and translate its streamed output into
//! miumiu's `AgentEvent`s.
//!
//! `rig::Agent` owns the tool-execution loop (model → tool calls → execute →
//! feed results → repeat until no tool calls or `max_turns`). We build a
//! per-provider `Agent<M>` from the routed model, hand it our tools via the
//! `DispatchTool` shim, drive its streaming multi-turn prompt, and forward
//! streamed text/reasoning as `AgentEvent`s on the broadcast channel.
//!
//! Tool events (`ToolStart`/`ToolEnd`) are emitted by the `DispatchTool` shim
//! itself (which has the real `success`/`error`), not derived from the stream.
//!
//! History: rig's `FinalResponse::history()` returns only the *current turn's*
//! messages, so we prepend the prior history to produce the full accumulated
//! conversation for the caller to store.
//!
//! Known gap: `stop_reason` is `Stop` on normal completion; `Length` /
//! `ContentFilter` would require downcasting the provider raw response.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use rig_core::agent::{AgentBuilder, HookAction, MultiTurnStreamItem, PromptHook, ToolCallHookAction};
use rig_core::completion::{CompletionModel, GetTokenUsage, Message as RigMessage};
use rig_core::streaming::{StreamedAssistantContent, StreamingPrompt};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::agent::dispatch::ToolDispatch;
use crate::agent::types::AgentEvent;
use crate::llm::providers::agent_tools::DispatchTool;
use crate::llm::types::StopReason;

/// Per-request hook: cooperative cancellation. House gating + lifecycle hooks
/// stay below the `DispatchTool` shim (inside `ToolRegistry::execute`), so this
/// hook is abort-only. It checks the flag at every lifecycle point rig exposes
/// — before each model call, before each tool call, and on each text delta —
/// so an abort lands mid-stream rather than only at turn boundaries. Cloned per
/// concurrent tool call by rig; shares the flag via `Arc`.
#[derive(Clone)]
pub struct AbortHook {
    aborted: Arc<AtomicBool>,
}

impl AbortHook {
    pub fn new(aborted: Arc<AtomicBool>) -> Self {
        Self { aborted }
    }

    fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

impl<M: CompletionModel> PromptHook<M> for AbortHook {
    fn on_completion_call(
        &self,
        _prompt: &RigMessage,
        _history: &[RigMessage],
    ) -> impl std::future::Future<Output = HookAction> + Send {
        let aborted = self.aborted();
        async move {
            if aborted {
                HookAction::terminate("aborted by caller")
            } else {
                HookAction::cont()
            }
        }
    }

    fn on_tool_call(
        &self,
        _tool_name: &str,
        _tool_call_id: Option<String>,
        _internal_call_id: &str,
        _args: &str,
    ) -> impl std::future::Future<Output = ToolCallHookAction> + Send {
        let aborted = self.aborted();
        async move {
            if aborted {
                ToolCallHookAction::terminate("aborted by caller")
            } else {
                ToolCallHookAction::cont()
            }
        }
    }

    fn on_text_delta(
        &self,
        _text_delta: &str,
        _aggregated_text: &str,
    ) -> impl std::future::Future<Output = HookAction> + Send {
        let aborted = self.aborted();
        async move {
            if aborted {
                HookAction::terminate("aborted by caller")
            } else {
                HookAction::cont()
            }
        }
    }
}

/// Inputs for one agent turn. `history` is rig-native (the canonical loop
/// representation); the model is supplied separately by the per-provider entry
/// point so the loop stays generic over `M`.
pub struct AgentRunParams {
    pub system_prompt: Option<String>,
    pub history: Vec<RigMessage>,
    pub prompt: RigMessage,
    pub dispatch: Arc<dyn ToolDispatch>,
    pub max_turns: usize,
    pub aborted: Arc<AtomicBool>,
    pub events: broadcast::Sender<AgentEvent>,
}

/// What the agent loop produced for one turn.
pub struct AgentRunOutput {
    /// Full accumulated conversation history (prior history + this turn's user,
    /// assistant, and tool messages), excluding the preamble. The caller stores
    /// this for the next turn's `with_history`.
    pub history: Vec<RigMessage>,
    pub stop_reason: StopReason,
}

/// Build a `rig::Agent<M>` from the routed model, drive its streaming
/// multi-turn loop, and emit `AgentEvent`s onto `params.events`. Generic over
/// the concrete provider model `M` (the loop lives below the provider boundary,
/// monomorphized per provider).
pub async fn run_agent_with_model<M>(model: M, params: AgentRunParams) -> Result<AgentRunOutput>
where
    M: CompletionModel + 'static,
    M::StreamingResponse:
        Clone + Unpin + Send + Sync + Serialize + DeserializeOwned + GetTokenUsage + 'static,
{
    let AgentRunParams {
        system_prompt,
        history,
        prompt,
        dispatch,
        max_turns,
        aborted,
        events,
    } = params;

    // rig's FinalResponse.history() is turn-only; keep the prior history so we
    // can return the full accumulated conversation.
    let prior_history = history.clone();

    let tools = DispatchTool::boxed_set(dispatch, events.clone());

    let mut builder = AgentBuilder::new(model);
    if let Some(system) = system_prompt.as_deref() {
        if !system.is_empty() {
            builder = builder.preamble(system);
        }
    }
    let agent = builder.tools(tools).default_max_turns(max_turns).build();

    let hook = AbortHook::new(aborted);
    let mut stream = agent
        .stream_prompt(prompt)
        .with_history(history)
        .multi_turn(max_turns)
        .with_hook(hook)
        .await;

    let mut final_history: Option<Vec<RigMessage>> = None;

    while let Some(item) = stream.next().await {
        match item {
            Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                StreamedAssistantContent::Text(text) => {
                    let _ = events.send(AgentEvent::TextDelta { delta: text.text });
                }
                StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                    let _ = events.send(AgentEvent::Reasoning { delta: reasoning });
                }
                // Tool calls/results are surfaced by the DispatchTool shim;
                // full reasoning blocks, tool-call deltas, and the raw final
                // response are not surfaced here.
                StreamedAssistantContent::Reasoning(_)
                | StreamedAssistantContent::ToolCall { .. }
                | StreamedAssistantContent::ToolCallDelta { .. }
                | StreamedAssistantContent::Final(_) => {}
            },
            // Tool results are emitted by the shim; ignore the stream copy.
            Ok(MultiTurnStreamItem::StreamUserItem(_)) => {}
            Ok(MultiTurnStreamItem::FinalResponse(final_response)) => {
                if let Some(turn) = final_response.history() {
                    let mut full = prior_history.clone();
                    full.extend(turn.iter().cloned());
                    final_history = Some(full);
                }
            }
            // `MultiTurnStreamItem` is `#[non_exhaustive]`.
            Ok(_) => {}
            Err(error) => {
                return Err(anyhow::anyhow!(error.to_string()));
            }
        }
    }

    Ok(AgentRunOutput {
        history: final_history.unwrap_or(prior_history),
        stop_reason: StopReason::Stop,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    struct EchoDispatch;

    #[async_trait]
    impl ToolDispatch for EchoDispatch {
        fn tools(&self) -> Vec<crate::agent::types::AgentTool> {
            vec![crate::agent::types::AgentTool {
                name: "echo".into(),
                description: "echoes input".into(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } }
                }),
            }]
        }
        async fn dispatch(
            &self,
            _name: &str,
            args: serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(json!({ "echoed": args }))
        }
    }

    fn params(
        history: Vec<RigMessage>,
        prompt: RigMessage,
        aborted: bool,
        events: broadcast::Sender<AgentEvent>,
    ) -> AgentRunParams {
        AgentRunParams {
            system_prompt: Some("be terse".to_string()),
            history,
            prompt,
            dispatch: Arc::new(EchoDispatch),
            max_turns: 5,
            aborted: Arc::new(AtomicBool::new(aborted)),
            events,
        }
    }

    #[tokio::test]
    async fn drives_rig_loop_tool_then_text_and_emits_events() {
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("call_1", "echo", json!({ "text": "hi" })),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);

        let (tx, mut rx) = broadcast::channel::<AgentEvent>(64);
        let out = run_agent_with_model(model, params(Vec::new(), RigMessage::user("please echo"), false, tx))
            .await
            .expect("agent run");

        assert!(!out.history.is_empty());

        let mut saw_tool_start = false;
        let mut saw_tool_end = false;
        let mut text = String::new();
        while let Ok(event) = rx.try_recv() {
            match event {
                AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo" => {
                    saw_tool_start = true
                }
                AgentEvent::ToolEnd { tool_name, success, .. } if tool_name == "echo" => {
                    saw_tool_end = success
                }
                AgentEvent::TextDelta { delta } => text.push_str(&delta),
                _ => {}
            }
        }
        assert!(saw_tool_start, "expected ToolStart(echo) from the shim");
        assert!(saw_tool_end, "expected successful ToolEnd(echo) from the shim");
        assert!(text.contains("done"), "expected final text, got {text:?}");
    }

    #[tokio::test]
    async fn accumulates_prior_history() {
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
        let prior = vec![RigMessage::user("earlier turn")];
        let out = run_agent_with_model(model, params(prior, RigMessage::user("new"), false, tx))
            .await
            .unwrap();
        // Prior message is retained, not discarded.
        assert!(out.history.len() >= 2, "history should accumulate, got {}", out.history.len());
    }

    #[tokio::test]
    async fn abort_flag_terminates_before_first_call() {
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("never reached"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(64);
        let out =
            run_agent_with_model(model, params(Vec::new(), RigMessage::user("hi"), true, tx)).await;
        assert!(out.is_err());
    }
}
