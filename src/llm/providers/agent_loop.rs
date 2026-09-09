//! Model/tool driver with awaited history boundaries before dispatch and reuse.
//! Provider wire formats and SSE aggregation remain in rig.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::Result;
use futures::StreamExt;
use rig_core::agent::{HookAction, PromptHook, ToolCallHookAction};
use rig_core::completion::{AssistantContent, ToolDefinition};
use rig_core::completion::{CompletionModel, GetTokenUsage, Message as RigMessage};
use rig_core::message::{ToolResult, ToolResultContent, UserContent};
use rig_core::streaming::StreamedAssistantContent;
use rig_core::tool::ToolDyn;
use rig_core::OneOrMany;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, TokenUsage};
use crate::llm::types::StopReason;
use crate::runtime::context::{ContextTurn, WindowBudget};
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::MiumiuTool;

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
    /// The actual execution path awaits this sink; broadcast is presentation.
    pub context: Option<Arc<ContextTurn>>,
    /// Shared across provider retries and fallback. Once progress is accepted,
    /// retrying the whole agent turn could duplicate text or external effects.
    pub replay_guard: Arc<AtomicBool>,
    pub model_context_limit: u32,
    pub model_input_limit: Option<u32>,
    pub explicit_context_budget: Option<usize>,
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
    let guard = params.replay_guard.clone();
    let result = drive_model(model, params).await;
    result.map_err(|error| {
        if guard.load(Ordering::SeqCst) {
            error.context(NonReplayableAgentError)
        } else {
            error
        }
    })
}

#[derive(Debug, thiserror::Error)]
#[error("agent progress is durable; restarting the turn is unsafe")]
pub struct NonReplayableAgentError;

async fn emit(params: &AgentRunParams, event: AgentEvent) -> Result<()> {
    if let Some(context) = &params.context {
        context.emit(event.clone()).await?;
    }
    let _ = params.events.send(event);
    Ok(())
}

async fn drive_model<M>(model: M, params: AgentRunParams) -> Result<AgentRunOutput>
where
    M: CompletionModel + 'static,
    M::StreamingResponse:
        Clone + Unpin + Send + Sync + Serialize + DeserializeOwned + GetTokenUsage + 'static,
{
    let budget = if params.context.is_some() {
        Some(WindowBudget::resolve(
            params.model_context_limit,
            params.model_input_limit,
            params.model_output_limit,
            params.explicit_context_budget,
        )?)
    } else {
        None
    };
    let mut history = params.history.clone();
    history.push(params.prompt.clone());
    let hook = AbortHook::new(params.aborted.clone(), params.events.clone());
    let mut usage = TokenUsage::default();
    let mut last_output_tokens = 0;
    for turn in 0..params.max_turns {
        anyhow::ensure!(!hook.aborted(), "aborted by caller");
        let system = format!(
            "{}\n\nModel responses remaining in this run: {} (including this response). Reserve the final response for the result or an honest handoff of unfinished work. Complete necessary tools and save reusable context before that response. Batch independent tool calls when possible; stop gathering evidence once it is sufficient.",
            params.system_prompt.as_deref().unwrap_or_default(),
            params.max_turns - turn,
        );
        let mut snapshot_attempt = 0;
        let tools = loop {
            let (registered, epoch) = if let Some(context) = &params.context {
                let (tools, epoch) = context.coordinator.model_tools(&params.registry).await?;
                (tools, Some(epoch))
            } else {
                (params.registry.list_tools(), None)
            };
            let tools = registered
                .into_iter()
                .filter(|tool| {
                    tool.allowed_agent_types.is_empty()
                        || tool.allowed_agent_types.contains(&params.agent_kind)
                })
                .map(|tool| ToolDefinition {
                    name: tool.name,
                    description: tool.description,
                    parameters: tool.input_schema,
                })
                .collect::<Vec<_>>();
            if let (Some(context), Some(budget)) = (&params.context, &budget) {
                context
                    .prepare_window(
                        &model,
                        &mut history,
                        Some(&system),
                        &tools,
                        budget,
                        &params.aborted,
                        &params.replay_guard,
                    )
                    .await?;
                if Some(context.coordinator.availability_epoch().await?) != epoch {
                    snapshot_attempt += 1;
                    anyhow::ensure!(
                        snapshot_attempt < 3,
                        "context kept changing before model dispatch"
                    );
                    continue;
                }
            }
            break tools;
        };
        // A persisted message start already makes this attempt non-replayable.
        if params.context.is_some() {
            params.replay_guard.store(true, Ordering::SeqCst);
        }
        emit(&params, AgentEvent::TurnStart { turn }).await?;
        let prompt = history
            .last()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("empty model window"))?;
        let mut request = model
            .completion_request(prompt)
            .messages(history[..history.len() - 1].to_vec())
            .tools(tools.clone());
        request = request.preamble(system);
        if let Some(budget) = &budget {
            request = request.max_tokens(budget.output_tokens as u64);
        }
        let mut stream = request.stream().await?;
        let mut meaningful = false;
        while let Some(item) = stream.next().await {
            anyhow::ensure!(!hook.aborted(), "aborted by caller");
            match item? {
                StreamedAssistantContent::Text(text) => {
                    meaningful |= !text.text.is_empty();
                    params.replay_guard.store(true, Ordering::SeqCst);
                    emit(&params, AgentEvent::TextDelta { delta: text.text }).await?;
                }
                StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                    params.replay_guard.store(true, Ordering::SeqCst);
                    emit(&params, AgentEvent::Reasoning { delta: reasoning }).await?;
                }
                StreamedAssistantContent::ToolCall { .. } => {
                    meaningful = true;
                }
                StreamedAssistantContent::Reasoning(_)
                | StreamedAssistantContent::ToolCallDelta { .. }
                | StreamedAssistantContent::Final(_) => {}
            }
        }
        anyhow::ensure!(!hook.aborted(), "aborted by caller");
        let calls: Vec<_> = stream
            .choice
            .iter()
            .filter_map(|part| match part {
                AssistantContent::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();
        anyhow::ensure!(
            meaningful || !calls.is_empty(),
            "model returned no text or tool calls"
        );
        if let Some(tokens) = stream
            .response
            .as_ref()
            .and_then(GetTokenUsage::token_usage)
        {
            usage.input_tokens += tokens.input_tokens;
            usage.output_tokens += tokens.output_tokens;
            usage.total_tokens += tokens.total_tokens;
            last_output_tokens = tokens.output_tokens;
        }
        let message = RigMessage::Assistant {
            id: stream.message_id.clone(),
            content: stream.choice.clone(),
        };
        if let Some(context) = &params.context {
            context.finish_model(&message).await?;
        }
        history.push(message);
        if calls.is_empty() {
            let stop_reason = determine_stop_reason(
                &history,
                last_output_tokens,
                budget.as_ref().map_or(params.model_output_limit, |budget| {
                    budget.output_tokens as u32
                }),
            );
            return Ok(AgentRunOutput {
                history,
                stop_reason,
                usage,
            });
        }
        let mut results = Vec::new();
        let call_count = calls.len();
        let mut call_ids = std::collections::HashSet::new();
        for call in calls {
            anyhow::ensure!(
                call_ids.insert(call.id.clone()),
                "duplicate provider tool call id"
            );
            anyhow::ensure!(!hook.aborted(), "aborted by caller");
            let args = serde_json::to_string(&call.function.arguments)?;
            anyhow::ensure!(
                !hook.is_repetitive_call(&call.function.name, &args),
                "agent loop terminated: repetitive tool call '{}' detected",
                call.function.name
            );
            let tool = params.registry.get(&call.function.name).ok_or_else(|| {
                anyhow::anyhow!("model requested unknown tool '{}'", call.function.name)
            })?;
            // Include the model turn so provider-local IDs cannot collide across calls.
            let identity = format!(
                "{}:{turn}:{}",
                params
                    .run_context
                    .as_ref()
                    .map_or("agent", |run| run.run_id.as_str()),
                call.id
            );
            let mut shim = MiumiuTool::new(params.registry.clone(), &tool, params.agent_kind)
                .with_call_id(identity)
                .with_events(params.events.clone());
            if let Some(run) = &params.run_context {
                shim = shim.with_run_context(run.clone());
            }
            if let Some(context) = &params.context {
                shim = shim.with_context(context.clone());
            }
            params.replay_guard.store(true, Ordering::SeqCst);
            // A persistence error is terminal. Tool failures themselves are returned
            // as tool output by the shim after persisting their actual outcome.
            let mut output = shim.call(args).await?;
            if let Some(budget) = &budget {
                output = crate::runtime::context::bounded_tool_output(
                    &output,
                    budget.tool_bytes(call_count),
                );
            }
            results.push(UserContent::ToolResult(ToolResult {
                id: call.id,
                call_id: call.call_id,
                content: ToolResultContent::from_tool_output(output),
            }));
        }
        history.push(RigMessage::User {
            content: OneOrMany::many(results)?,
        });
    }
    // Preserve the final paired tool messages for a subsequent continuation.
    Ok(AgentRunOutput {
        history,
        stop_reason: StopReason::ToolCalls,
        usage,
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
            context: None,
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            explicit_context_budget: None,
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
