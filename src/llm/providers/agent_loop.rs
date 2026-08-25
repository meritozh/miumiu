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

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures::StreamExt;
use rig_core::agent::{
    AgentBuilder, HookAction, MultiTurnStreamItem, PromptHook, StreamingError, ToolCallHookAction,
};
use rig_core::completion::{
    request::PromptError, CompletionModel, GetTokenUsage, Message as RigMessage,
};
use rig_core::streaming::{StreamedAssistantContent, StreamingPrompt};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, AgentRunBudget, TokenUsage};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::llm::types::StopReason;
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::build_tool_set_from_snapshot;

/// Rig's finite loop is used as an implementation epoch, never as a task
/// completion policy. Reaching it checkpoints history and immediately resumes.
const RIG_EPOCH_MAX_TURNS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlledStop {
    Cancelled,
    Stalled,
    IterationLimit,
    TokenBudget,
    Deadline,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentLoopError {
    #[error("aborted by caller")]
    Cancelled,
    #[error("agent loop stalled on repetitive tool calls")]
    Stalled,
}

impl ControlledStop {
    fn stop_reason(self) -> Option<StopReason> {
        match self {
            Self::IterationLimit => Some(StopReason::IterationLimit),
            Self::TokenBudget => Some(StopReason::TokenBudget),
            Self::Deadline => Some(StopReason::Deadline),
            Self::Cancelled | Self::Stalled => None,
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Cancelled => "aborted by caller",
            Self::Stalled => "agent loop stalled on repetitive tool calls",
            Self::IterationLimit => "model iteration budget exhausted",
            Self::TokenBudget => "token budget exhausted",
            Self::Deadline => "agent run deadline exhausted",
        }
    }
}

pub(crate) struct AgentRunControl {
    budget: AgentRunBudget,
    started_at: tokio::time::Instant,
    model_iterations: AtomicUsize,
    usage: Mutex<TokenUsage>,
    stop: Mutex<Option<ControlledStop>>,
}

impl AgentRunControl {
    pub(crate) fn new(budget: AgentRunBudget) -> Self {
        Self {
            budget,
            started_at: tokio::time::Instant::now(),
            model_iterations: AtomicUsize::new(0),
            usage: Mutex::new(TokenUsage::default()),
            stop: Mutex::new(None),
        }
    }

    fn before_completion(&self, aborted: bool) -> std::result::Result<usize, ControlledStop> {
        if aborted {
            return Err(self.stop(ControlledStop::Cancelled));
        }
        if self
            .budget
            .max_duration
            .is_some_and(|limit| self.started_at.elapsed() >= limit)
        {
            return Err(self.stop(ControlledStop::Deadline));
        }
        if self
            .budget
            .max_total_tokens
            .is_some_and(|limit| self.usage().total_tokens >= limit.get())
        {
            return Err(self.stop(ControlledStop::TokenBudget));
        }

        let current = self.model_iterations.load(Ordering::SeqCst);
        if self
            .budget
            .max_model_iterations
            .is_some_and(|limit| current >= limit.get())
        {
            return Err(self.stop(ControlledStop::IterationLimit));
        }
        Ok(self.model_iterations.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn external_stop(&self, aborted: bool) -> Option<ControlledStop> {
        if aborted {
            return Some(self.stop(ControlledStop::Cancelled));
        }
        if self
            .budget
            .max_duration
            .is_some_and(|limit| self.started_at.elapsed() >= limit)
        {
            return Some(self.stop(ControlledStop::Deadline));
        }
        None
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.budget
            .max_duration
            .and_then(|limit| self.started_at.checked_add(limit))
    }

    fn record_usage(&self, usage: TokenUsage) {
        let mut total = self.usage.lock().unwrap_or_else(|error| error.into_inner());
        total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
        total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
        total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
    }

    fn replace_usage(&self, usage: TokenUsage) {
        *self.usage.lock().unwrap_or_else(|error| error.into_inner()) = usage;
    }

    fn usage(&self) -> TokenUsage {
        self.usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn model_iterations(&self) -> usize {
        self.model_iterations.load(Ordering::SeqCst)
    }

    fn stop(&self, reason: ControlledStop) -> ControlledStop {
        let mut stored = self.stop.lock().unwrap_or_else(|error| error.into_inner());
        let selected = stored.unwrap_or(reason);
        *stored = Some(selected);
        selected
    }

    fn stopped(&self) -> Option<ControlledStop> {
        *self.stop.lock().unwrap_or_else(|error| error.into_inner())
    }
}

async fn await_before_deadline<F>(
    control: &AgentRunControl,
    future: F,
) -> std::result::Result<F::Output, ControlledStop>
where
    F: std::future::Future,
{
    let Some(deadline) = control.deadline() else {
        return Ok(future.await);
    };
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| control.stop(ControlledStop::Deadline))
}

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
    control: Arc<AgentRunControl>,
    /// Tracks recent (tool_name, args) pairs for repetitive-call detection.
    /// We keep a rolling window of the last N calls.
    recent_calls: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

/// Maximum number of identical (tool, args) calls before we break the loop.
const MAX_IDENTICAL_CALLS: usize = 3;
/// Window size for tracking recent tool calls.
const RECENT_CALLS_WINDOW: usize = 16;

impl AbortHook {
    fn new(
        aborted: Arc<AtomicBool>,
        events: broadcast::Sender<AgentEvent>,
        control: Arc<AgentRunControl>,
    ) -> Self {
        Self {
            aborted,
            events,
            control,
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
        let control = self.control.clone();
        async move {
            let turn = match control.before_completion(aborted) {
                Ok(turn) => turn,
                Err(reason) => return HookAction::terminate(reason.message()),
            };
            let _ = events.send(AgentEvent::TurnStart { turn });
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
        let control = self.control.clone();
        let tool_name = tool_name.to_string();
        async move {
            if let Some(reason) = control.external_stop(aborted) {
                return ToolCallHookAction::terminate(reason.message());
            }
            if repetitive {
                let reason = control.stop(ControlledStop::Stalled);
                tracing::warn!(
                    tool = %tool_name,
                    "detected repetitive tool call ({MAX_IDENTICAL_CALLS}x identical), terminating agent loop"
                );
                return ToolCallHookAction::terminate(reason.message());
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
        let control = self.control.clone();
        async move {
            match control.external_stop(aborted) {
                Some(reason) => HookAction::terminate(reason.message()),
                None => HookAction::cont(),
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
    pub canonical_prompt: RigMessage,
    pub registry: Arc<ToolRegistry>,
    pub(crate) control: Arc<AgentRunControl>,
    pub max_context_messages: usize,
    pub max_context_tokens: Option<usize>,
    pub aborted: Arc<AtomicBool>,
    pub events: broadcast::Sender<AgentEvent>,
    /// Model's max output tokens (from catalog), used to detect
    /// `StopReason::Length` (truncation). 0 = unknown / don't check.
    pub model_output_limit: u32,
    /// Feature scope whose immutable tool snapshot is exposed for this turn.
    pub feature_scope: FeatureScopeId,
    pub feature_snapshot: Arc<FeatureSnapshot>,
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
    pub compaction_summary: Option<String>,
    pub canonical_prompt_applied: bool,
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
        canonical_prompt,
        registry,
        control,
        max_context_messages,
        max_context_tokens,
        aborted,
        events,
        model_output_limit,
        feature_scope,
        feature_snapshot,
        run_context,
    } = params;

    let initial_history_len = history.len();
    let tool_snapshot = registry.snapshot(feature_scope, &feature_snapshot);
    let hook = AbortHook::new(aborted, events.clone(), control.clone());
    let mut epoch_history = history;
    let mut epoch_prompt = prompt;
    let mut epoch = 0_u64;
    let mut compacted_messages = 0_u64;
    let mut compaction_summary: Option<String> = None;
    let mut initial_prompt_canonicalized = false;

    loop {
        epoch = epoch.saturating_add(1);
        let usage_before_epoch = control.usage();
        let tools = build_tool_set_from_snapshot(
            tool_snapshot.clone(),
            run_context.clone(),
            None,
            Some(events.clone()),
        );
        let mut builder = AgentBuilder::new(model.clone());
        let preamble = merge_preamble(system_prompt.as_deref(), compaction_summary.as_deref());
        if let Some(preamble) = preamble {
            builder = builder.preamble(&preamble);
        }
        let agent = builder
            .tools(tools)
            .default_max_turns(RIG_EPOCH_MAX_TURNS)
            .build();
        let history_before_epoch = epoch_history.clone();
        let stream_future = agent
            .stream_prompt(epoch_prompt)
            .with_history(epoch_history)
            .multi_turn(RIG_EPOCH_MAX_TURNS)
            .with_hook(hook.clone());
        let mut stream = match await_before_deadline(
            &control,
            std::future::IntoFuture::into_future(stream_future),
        )
        .await
        {
            Ok(stream) => stream,
            Err(_) => {
                let mut history = history_before_epoch;
                if !initial_prompt_canonicalized {
                    canonicalize_initial_prompt(
                        &mut history,
                        initial_history_len,
                        &canonical_prompt,
                    );
                }
                emit_progress(&events, epoch, &control, compacted_messages);
                return Ok(AgentRunOutput {
                    history,
                    stop_reason: StopReason::Deadline,
                    usage: control.usage(),
                    compaction_summary,
                    canonical_prompt_applied: true,
                });
            }
        };
        let mut completed_history: Option<Vec<RigMessage>> = None;
        let mut rollover_history: Option<Vec<RigMessage>> = None;
        let mut controlled_history: Option<Vec<RigMessage>> = None;

        loop {
            let item = match await_before_deadline(&control, stream.next()).await {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(_) => {
                    controlled_history = Some(history_before_epoch.clone());
                    break;
                }
            };
            match item {
                Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => match content {
                    StreamedAssistantContent::Text(text) => {
                        let _ = events.send(AgentEvent::TextDelta { delta: text.text });
                    }
                    StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                        let _ = events.send(AgentEvent::Reasoning { delta: reasoning });
                    }
                    StreamedAssistantContent::Final(response) => {
                        if let Some(usage) = response.token_usage() {
                            control.record_usage(TokenUsage {
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                total_tokens: usage.total_tokens,
                            });
                        }
                    }
                    StreamedAssistantContent::Reasoning(_)
                    | StreamedAssistantContent::ToolCall { .. }
                    | StreamedAssistantContent::ToolCallDelta { .. } => {}
                },
                Ok(MultiTurnStreamItem::StreamUserItem(_)) => {}
                Ok(MultiTurnStreamItem::FinalResponse(final_response)) => {
                    let usage = final_response.usage();
                    control.replace_usage(sum_usage(
                        &usage_before_epoch,
                        &TokenUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            total_tokens: usage.total_tokens,
                        },
                    ));
                    if let Some(turn) = final_response.history() {
                        let mut full = history_before_epoch.clone();
                        full.extend(turn.iter().cloned());
                        completed_history = Some(full);
                    }
                }
                Ok(_) => {}
                Err(StreamingError::Prompt(error)) => match *error {
                    PromptError::MaxTurnsError { chat_history, .. } => {
                        rollover_history = Some(*chat_history);
                        break;
                    }
                    PromptError::PromptCancelled { chat_history, .. }
                        if control.stopped().is_some() =>
                    {
                        controlled_history = Some(chat_history);
                        break;
                    }
                    error => return Err(anyhow::anyhow!(error.to_string())),
                },
                Err(error) => return Err(anyhow::anyhow!(error.to_string())),
            }
        }

        if let Some(mut history) = completed_history {
            if !initial_prompt_canonicalized {
                canonicalize_initial_prompt(&mut history, initial_history_len, &canonical_prompt);
            }
            emit_progress(&events, epoch, &control, compacted_messages);
            let usage = control.usage();
            let stop_reason =
                determine_stop_reason(&history, usage.output_tokens, model_output_limit);
            return Ok(AgentRunOutput {
                history,
                stop_reason,
                usage,
                compaction_summary,
                canonical_prompt_applied: true,
            });
        }

        if let Some(stop) = control.stopped() {
            let mut history = controlled_history.unwrap_or(history_before_epoch);
            if !initial_prompt_canonicalized {
                canonicalize_initial_prompt(&mut history, initial_history_len, &canonical_prompt);
            }
            emit_progress(&events, epoch, &control, compacted_messages);
            if let Some(stop_reason) = stop.stop_reason() {
                return Ok(AgentRunOutput {
                    history,
                    stop_reason,
                    usage: control.usage(),
                    compaction_summary,
                    canonical_prompt_applied: true,
                });
            }
            return Err(match stop {
                ControlledStop::Cancelled => AgentLoopError::Cancelled.into(),
                ControlledStop::Stalled => AgentLoopError::Stalled.into(),
                ControlledStop::IterationLimit
                | ControlledStop::TokenBudget
                | ControlledStop::Deadline => {
                    unreachable!("budget stops return typed output")
                }
            });
        }

        let mut history = rollover_history.ok_or_else(|| {
            anyhow::anyhow!("Rig epoch ended without a final response or continuation history")
        })?;
        if !initial_prompt_canonicalized {
            canonicalize_initial_prompt(&mut history, initial_history_len, &canonical_prompt);
            initial_prompt_canonicalized = true;
        }
        epoch_prompt = history
            .pop()
            .ok_or_else(|| anyhow::anyhow!("Rig epoch continuation has no pending prompt"))?;
        let dropped = compact_epoch_history(&mut history, max_context_messages, max_context_tokens);
        compacted_messages = compacted_messages.saturating_add(dropped.len() as u64);
        merge_compaction_summary(&mut compaction_summary, &dropped);
        epoch_history = history;
        emit_progress(&events, epoch, &control, compacted_messages);
    }
}

fn sum_usage(left: &TokenUsage, right: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
    }
}

fn merge_preamble(base: Option<&str>, summary: Option<&str>) -> Option<String> {
    match (base.filter(|value| !value.is_empty()), summary) {
        (Some(base), Some(summary)) => Some(format!("{base}\n\nEarlier work summary:\n{summary}")),
        (Some(base), None) => Some(base.to_string()),
        (None, Some(summary)) => Some(format!("Earlier work summary:\n{summary}")),
        (None, None) => None,
    }
}

fn canonicalize_initial_prompt(
    history: &mut Vec<RigMessage>,
    initial_history_len: usize,
    canonical_prompt: &RigMessage,
) {
    crate::agent::core::restore_canonical_turn_prompt(
        history,
        initial_history_len,
        canonical_prompt.clone(),
    );
}

fn compact_epoch_history(
    history: &mut Vec<RigMessage>,
    max_messages: usize,
    max_tokens: Option<usize>,
) -> Vec<RigMessage> {
    crate::agent::core::compact_history_with_policy(history, max_messages, max_tokens)
}

fn merge_compaction_summary(summary: &mut Option<String>, dropped: &[RigMessage]) {
    if dropped.is_empty() {
        return;
    }
    let addition = crate::agent::core::local_compact_summary(dropped);
    let merged = match summary.take() {
        Some(existing) => format!("{existing}\n\n{addition}"),
        None => addition,
    };
    let bounded = if merged.chars().count() > 4_000 {
        merged
            .chars()
            .rev()
            .take(4_000)
            .collect::<String>()
            .chars()
            .rev()
            .collect()
    } else {
        merged
    };
    *summary = Some(bounded);
}

fn emit_progress(
    events: &broadcast::Sender<AgentEvent>,
    epoch: u64,
    control: &AgentRunControl,
    compacted_messages: u64,
) {
    let _ = events.send(AgentEvent::Progress {
        epoch,
        model_iterations: control.model_iterations() as u64,
        compacted_messages,
        usage: control.usage(),
    });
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
    use crate::features::{FeatureId, FeatureScopeId, WORKSPACE_READ};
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
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::GLOBAL,
                Tool {
                    name: "echo".into(),
                    description: "echoes input".into(),
                    input_schema: json!({"type": "object"}),
                    output_schema: json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        registry
    }

    fn params(
        history: Vec<RigMessage>,
        prompt: RigMessage,
        aborted: bool,
        events: broadcast::Sender<AgentEvent>,
    ) -> AgentRunParams {
        let budget = AgentRunBudget::default();
        AgentRunParams {
            system_prompt: Some("be terse".to_string()),
            history,
            canonical_prompt: prompt.clone(),
            prompt,
            registry: build_registry(),
            control: Arc::new(AgentRunControl::new(budget)),
            max_context_messages: 20,
            max_context_tokens: None,
            aborted: Arc::new(AtomicBool::new(aborted)),
            events,
            model_output_limit: 4096,
            feature_scope: FeatureScopeId::GLOBAL,
            feature_snapshot: Arc::new(crate::features::standard_snapshot()),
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

    #[tokio::test]
    async fn rig_epoch_limit_checkpoints_and_continues_until_completion() {
        let mut turns = (0..40)
            .map(|index| {
                vec![
                    MockStreamEvent::tool_call(
                        format!("call-{index}"),
                        "echo",
                        json!({ "index": index }),
                    ),
                    MockStreamEvent::final_response_with_default_usage(),
                ]
            })
            .collect::<Vec<_>>();
        turns.push(vec![
            MockStreamEvent::text("finished after rollover"),
            MockStreamEvent::final_response_with_default_usage(),
        ]);
        let model = MockCompletionModel::from_stream_turns(turns);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(512);

        let out = run_agent_with_model(
            model,
            params(Vec::new(), RigMessage::user("long task"), false, tx),
        )
        .await
        .unwrap();

        assert_eq!(out.stop_reason, StopReason::Stop);
        assert!(out.compaction_summary.is_some());
        let progress = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::Progress {
                    epoch,
                    model_iterations,
                    ..
                } => Some((epoch, model_iterations)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(progress.iter().any(|(epoch, _)| *epoch >= 2));
        assert!(progress
            .last()
            .is_some_and(|(_, iterations)| *iterations > 32));
    }

    #[tokio::test]
    async fn explicit_iteration_budget_returns_typed_stop_reason() {
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("call-1", "echo", json!({ "index": 1 })),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("must not run"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(64);
        let mut params = params(Vec::new(), RigMessage::user("bounded task"), false, tx);
        params.control = Arc::new(AgentRunControl::new(AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(1),
            ..Default::default()
        }));

        let out = run_agent_with_model(model, params).await.unwrap();

        assert_eq!(out.stop_reason, StopReason::IterationLimit);
    }

    #[test]
    fn token_and_deadline_budgets_stop_at_safe_boundaries() {
        let token_control = AgentRunControl::new(AgentRunBudget {
            max_total_tokens: std::num::NonZeroU64::new(10),
            ..Default::default()
        });
        token_control.record_usage(TokenUsage {
            total_tokens: 10,
            ..Default::default()
        });
        assert_eq!(
            token_control.before_completion(false),
            Err(ControlledStop::TokenBudget)
        );

        let deadline_control = AgentRunControl::new(AgentRunBudget {
            max_duration: Some(std::time::Duration::ZERO),
            ..Default::default()
        });
        assert_eq!(
            deadline_control.before_completion(false),
            Err(ControlledStop::Deadline)
        );
    }

    #[tokio::test]
    async fn wall_clock_deadline_interrupts_a_pending_wait() {
        let control = AgentRunControl::new(AgentRunBudget {
            max_duration: Some(std::time::Duration::from_millis(20)),
            ..Default::default()
        });

        let result = await_before_deadline(&control, std::future::pending::<()>()).await;

        assert_eq!(result, Err(ControlledStop::Deadline));
        assert_eq!(control.stopped(), Some(ControlledStop::Deadline));
    }
}
