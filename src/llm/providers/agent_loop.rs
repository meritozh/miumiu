//! Drive rig's multi-turn agent loop and translate its streamed output into
//! miumiu's `AgentEvent`s.
//!
//! `rig::Agent` owns the tool-execution loop (model → tool calls → execute →
//! feed results → repeat until no tool calls or `max_turns`). We build a
//! per-provider `Agent<M>` from the routed model, hand it our tools via
//! `MiumiuTool` (from `tools::rig_bridge`), drive its streaming multi-turn
//! prompt, and forward streamed text/reasoning as `AgentEvent`s.
//!
//! Tool events (`ToolStart`/`ToolEnd`) are emitted by `MiumiuTool` itself
//! (which has the real `success`/`error`), not derived from the stream.
//!
//! History: rig's `FinalResponse::history()` returns only the *current turn's*
//! messages, so we prepend the prior history to produce the full accumulated
//! conversation for the caller to store.
//!
//! `stop_reason` is `Stop` on normal completion; `Length` / `ContentFilter`
//! would require downcasting the provider raw response (future work).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use rig_core::agent::{
    AgentBuilder, HookAction, MultiTurnStreamItem, PromptHook, ToolCallHookAction,
};
use rig_core::completion::{CompletionModel, GetTokenUsage, Message as RigMessage};
use rig_core::streaming::{StreamedAssistantContent, StreamingPrompt};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, TokenUsage};
use crate::llm::types::StopReason;
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::build_tool_set;

/// Per-request hook: cooperative cancellation + repetitive-call detection.
///
/// It checks the abort flag at every lifecycle point rig exposes — before each
/// model call, before each tool call, and on each text delta — so an abort lands
/// mid-stream rather than only at turn boundaries. It also tracks recent tool
/// calls to detect when the model is stuck in a repetitive loop (same tool +
/// same args called repeatedly), terminating the agent loop before the turn
/// limit is exhausted. Cloned per concurrent tool call by rig; shares state via
/// `Arc`.
#[derive(Clone)]
pub struct AbortHook {
    aborted: Arc<AtomicBool>,
    events: broadcast::Sender<AgentEvent>,
    /// Tracks recent (tool_name, args) pairs for repetitive-call detection.
    /// We keep a rolling window of the last N calls.
    recent_calls: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

/// Maximum number of identical (tool, args) calls before we break the loop.
const MAX_IDENTICAL_CALLS: usize = 3;
/// Window size for tracking recent tool calls.
const RECENT_CALLS_WINDOW: usize = 16;

impl AbortHook {
    pub fn new(aborted: Arc<AtomicBool>, events: broadcast::Sender<AgentEvent>) -> Self {
        Self {
            aborted,
            events,
            recent_calls: Arc::new(std::sync::Mutex::new(Vec::with_capacity(
                RECENT_CALLS_WINDOW,
            ))),
        }
    }

    fn aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    /// Returns true if this (tool, args) pair has been called MAX_IDENTICAL_CALLS
    /// times in the recent window. Used to detect stuck tool loops.
    fn is_repetitive_call(&self, tool: &str, args: &str) -> bool {
        let mut calls = self.recent_calls.lock().unwrap_or_else(|e| e.into_inner());

        // Count how many times this exact (tool, args) appears in recent calls.
        let count = calls.iter().filter(|(t, a)| t == tool && a == args).count();

        if count >= MAX_IDENTICAL_CALLS {
            return true;
        }

        // Record this call in the window.
        calls.push((tool.to_string(), args.to_string()));
        if calls.len() > RECENT_CALLS_WINDOW {
            calls.remove(0);
        }
        false
    }
}

impl<M: CompletionModel> PromptHook<M> for AbortHook {
    fn on_completion_call(
        &self,
        _prompt: &RigMessage,
        _history: &[RigMessage],
    ) -> impl std::future::Future<Output = HookAction> + Send {
        let aborted = self.aborted();
        let events = self.events.clone();
        async move {
            if aborted {
                return HookAction::terminate("aborted by caller");
            }
            // Emit TurnStart — we don't know the exact turn number from here,
            // so we use 0 as a sentinel; consumers that care can count.
            let _ = events.send(AgentEvent::TurnStart { turn: 0 });
            HookAction::cont()
        }
    }

    fn on_tool_call(
        &self,
        tool_name: &str,
        _tool_call_id: Option<String>,
        _internal_call_id: &str,
        args: &str,
    ) -> impl std::future::Future<Output = ToolCallHookAction> + Send {
        let aborted = self.aborted();
        let repetitive = self.is_repetitive_call(tool_name, args);
        let events = self.events.clone();
        let tool_name = tool_name.to_string();
        async move {
            if aborted {
                return ToolCallHookAction::terminate("aborted by caller");
            }
            if repetitive {
                tracing::warn!(
                    tool = %tool_name,
                    "detected repetitive tool call ({MAX_IDENTICAL_CALLS}x identical), terminating agent loop"
                );
                let _ = events.send(AgentEvent::Error {
                    message: format!(
                        "agent loop terminated: repetitive tool call '{tool_name}' detected"
                    ),
                });
                return ToolCallHookAction::terminate("repetitive tool call detected");
            }
            ToolCallHookAction::cont()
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
    pub registry: Arc<ToolRegistry>,
    pub max_turns: usize,
    pub aborted: Arc<AtomicBool>,
    pub events: broadcast::Sender<AgentEvent>,
    /// Model's max output tokens (from catalog), used to detect
    /// `StopReason::Length` (truncation). 0 = unknown / don't check.
    pub model_output_limit: u32,
    /// Agent kind for tool permission filtering. `Main` agents can delegate;
    /// `Subagent` agents are blocked from the delegate tool.
    pub agent_kind: crate::tools::types::AgentKind,
    /// Durable execution identity supplied by the runtime.
    pub run_context: Option<RunContext>,
}

/// What the agent loop produced for one turn.
pub struct AgentRunOutput {
    /// Full accumulated conversation history (prior history + this turn's user,
    /// assistant, and tool messages), excluding the preamble. The caller stores
    /// this for the next turn's `with_history`.
    pub history: Vec<RigMessage>,
    pub stop_reason: StopReason,
    pub usage: TokenUsage,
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
        registry,
        max_turns,
        aborted,
        events,
        model_output_limit,
        agent_kind,
        run_context,
    } = params;

    // rig's FinalResponse.history() is turn-only; keep the prior history so we
    // can return the full accumulated conversation.
    let prior_history = history.clone();

    // Build tool set directly from registry (no ToolDispatch shim).
    let tools = build_tool_set(registry, agent_kind, run_context, Some(events.clone()));

    let mut builder = AgentBuilder::new(model);
    if let Some(system) = system_prompt.as_deref() {
        if !system.is_empty() {
            builder = builder.preamble(system);
        }
    }
    let agent = builder.tools(tools).default_max_turns(max_turns).build();

    let hook = AbortHook::new(aborted, events.clone());
    let mut stream = agent
        .stream_prompt(prompt)
        .with_history(history)
        .multi_turn(max_turns)
        .with_hook(hook)
        .await;

    let mut final_history: Option<Vec<RigMessage>> = None;
    let mut final_usage: Option<TokenUsage> = None;

    while let Some(item) = stream.next().await {
        match item {
            Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                StreamedAssistantContent::Text(text) => {
                    let _ = events.send(AgentEvent::TextDelta { delta: text.text });
                }
                StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                    let _ = events.send(AgentEvent::Reasoning { delta: reasoning });
                }
                // Tool calls/results are surfaced by MiumiuTool;
                // full reasoning blocks, tool-call deltas, and the raw final
                // response are not surfaced here.
                StreamedAssistantContent::Reasoning(_)
                | StreamedAssistantContent::ToolCall { .. }
                | StreamedAssistantContent::ToolCallDelta { .. }
                | StreamedAssistantContent::Final(_) => {}
            },
            // Tool results are emitted by MiumiuTool; ignore the stream copy.
            Ok(MultiTurnStreamItem::StreamUserItem(_)) => {}
            Ok(MultiTurnStreamItem::FinalResponse(final_response)) => {
                if let Some(turn) = final_response.history() {
                    let mut full = prior_history.clone();
                    full.extend(turn.iter().cloned());
                    final_history = Some(full);
                }
                let usage = final_response.usage();
                final_usage = Some(TokenUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                });
            }
            // `MultiTurnStreamItem` is `#[non_exhaustive]`.
            Ok(_) => {}
            Err(error) => {
                return Err(anyhow::anyhow!(error.to_string()));
            }
        }
    }

    // Determine stop_reason from the final history + usage.
    let output_tokens = final_usage.as_ref().map(|u| u.output_tokens).unwrap_or(0);
    let stop_reason = determine_stop_reason(
        final_history.as_deref().unwrap_or(&prior_history),
        output_tokens,
        model_output_limit,
    );

    Ok(AgentRunOutput {
        history: final_history.unwrap_or(prior_history),
        stop_reason,
        usage: final_usage.unwrap_or_default(),
    })
}

/// Infer `StopReason` from the final conversation state.
///
/// Priority:
/// 1. If the last assistant message has tool calls → `ToolCalls`
/// 2. If output tokens are close to the model limit → `Length`
/// 3. Otherwise → `Stop`
fn determine_stop_reason(
    history: &[RigMessage],
    output_tokens: u64,
    model_output_limit: u32,
) -> StopReason {
    // Check if last assistant message has tool calls.
    if let Some(RigMessage::Assistant { content, .. }) = history
        .iter()
        .rev()
        .find(|m| matches!(m, RigMessage::Assistant { .. }))
    {
        let has_tool_calls = content
            .iter()
            .any(|c| matches!(c, rig_core::completion::AssistantContent::ToolCall(_)));
        if has_tool_calls {
            return StopReason::ToolCalls;
        }
    }

    // Check for truncation.
    if crate::llm::providers::helpers::is_likely_truncated(output_tokens, model_output_limit) {
        return StopReason::Length;
    }

    StopReason::Stop
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::house::broker::House;
    use crate::tools::registry::ToolRegistry;
    use crate::tools::types::{Tool, ToolEffectContract, ToolHandler};
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    struct EchoHandler;

    #[async_trait::async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(
            &self,
            input: &serde_json::Value,
            _context: &crate::tools::types::ToolInvocationContext,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(json!({ "echoed": input }))
        }
    }

    fn build_registry() -> Arc<ToolRegistry> {
        let house = Arc::new(House::new(vec![]));
        let mut registry = ToolRegistry::new(house);
        registry.register(Tool {
            name: "echo".into(),
            description: "echoes input".into(),
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            required_tickets: vec![],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
            effect: ToolEffectContract::pure(),
            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            handler: Arc::new(EchoHandler),
        });
        Arc::new(registry)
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
            registry: build_registry(),
            max_turns: 5,
            aborted: Arc::new(AtomicBool::new(aborted)),
            events,
            model_output_limit: 4096,
            agent_kind: crate::tools::types::AgentKind::Main,
            run_context: None,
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
        let out = run_agent_with_model(
            model,
            params(Vec::new(), RigMessage::user("please echo"), false, tx),
        )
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
                AgentEvent::ToolEnd {
                    tool_name, success, ..
                } if tool_name == "echo" => saw_tool_end = success,
                AgentEvent::TextDelta { delta } => text.push_str(&delta),
                _ => {}
            }
        }
        assert!(saw_tool_start, "expected ToolStart(echo) from MiumiuTool");
        assert!(
            saw_tool_end,
            "expected successful ToolEnd(echo) from MiumiuTool"
        );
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
        assert!(
            out.history.len() >= 2,
            "history should accumulate, got {}",
            out.history.len()
        );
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

    #[tokio::test]
    async fn output_includes_usage() {
        use rig_core::completion::Usage;
        let mut usage = Usage::new();
        usage.input_tokens = 10;
        usage.output_tokens = 5;
        usage.total_tokens = 15;
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("hello"),
            MockStreamEvent::final_response(usage),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
        let out =
            run_agent_with_model(model, params(Vec::new(), RigMessage::user("hi"), false, tx))
                .await
                .unwrap();
        assert_eq!(out.usage.input_tokens, 10);
        assert_eq!(out.usage.output_tokens, 5);
        assert_eq!(out.usage.total_tokens, 15);
    }
}
