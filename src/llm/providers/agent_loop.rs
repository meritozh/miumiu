//! Model/tool driver with awaited history boundaries before dispatch and reuse.
//! Provider wire formats and SSE aggregation remain in rig.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

use crate::agent::types::{AgentEvent, AgentRunBudget, TokenUsage};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::llm::types::StopReason;
use crate::runtime::context::{ContextTurn, WindowBudget};
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::rig_bridge::MiumiuTool;

/// A finite implementation epoch bounds the working window, not task completion.
/// Reaching it checkpoints history and immediately resumes the same run.
const RIG_EPOCH_MAX_TURNS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlledStop {
    Reported,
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
    pub(crate) fn stop_reason(self) -> Option<StopReason> {
        match self {
            Self::Reported => Some(StopReason::Stop),
            Self::IterationLimit => Some(StopReason::IterationLimit),
            Self::TokenBudget => Some(StopReason::TokenBudget),
            Self::Deadline => Some(StopReason::Deadline),
            Self::Cancelled | Self::Stalled => None,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Reported => "execution report submitted",
            Self::Cancelled => "aborted by caller",
            Self::Stalled => "agent loop stalled on repetitive tool calls",
            Self::IterationLimit => "model iteration budget exhausted",
            Self::TokenBudget => "token budget exhausted",
            Self::Deadline => "agent run deadline exhausted",
        }
    }
}

impl std::fmt::Display for ControlledStop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for ControlledStop {}

pub(crate) struct AgentRunControl {
    pub(crate) execution: Option<crate::runtime::execution::ExecutionHandle>,
    budget: AgentRunBudget,
    started_at: tokio::time::Instant,
    model_iterations: AtomicUsize,
    usage: Mutex<Option<TokenUsage>>,
    stop: Mutex<Option<ControlledStop>>,
}

impl AgentRunControl {
    pub(crate) fn new(budget: AgentRunBudget) -> Self {
        Self {
            execution: None,
            budget,
            started_at: tokio::time::Instant::now(),
            model_iterations: AtomicUsize::new(0),
            usage: Mutex::new(None),
            stop: Mutex::new(None),
        }
    }

    pub(crate) fn with_execution(
        budget: AgentRunBudget,
        execution: Option<crate::runtime::execution::ExecutionHandle>,
    ) -> Self {
        let mut control = Self::new(budget);
        control.execution = execution;
        control
    }

    pub(crate) async fn admit_model(
        &self,
        kind: crate::runtime::execution::ModelCallKind,
        input: u64,
        output: u64,
    ) -> anyhow::Result<Option<crate::runtime::execution::ModelPermit>> {
        match &self.execution {
            Some(execution) => Ok(Some(
                execution
                    .model_call(self.model_iterations(), kind, input, output)
                    .await?,
            )),
            None => Ok(None),
        }
    }

    /// Check a model boundary without consuming an iteration. Checkpoint
    /// generation uses the same policy as ordinary task completions.
    pub(crate) fn check_before_completion(
        &self,
        aborted: bool,
    ) -> std::result::Result<(), ControlledStop> {
        if let Some(stop) = self.execution.as_ref().and_then(|e| e.stopped()) {
            return Err(self.stop(match stop {
                crate::runtime::execution::ExecutionStop::Reported => ControlledStop::Reported,
                crate::runtime::execution::ExecutionStop::Budget => ControlledStop::TokenBudget,
                _ => ControlledStop::Cancelled,
            }));
        }
        if let Some(stop) = self.external_stop(aborted) {
            return Err(stop);
        }
        if self
            .budget
            .max_total_tokens
            .is_some_and(|limit| self.usage().total_tokens >= limit.get())
        {
            return Err(self.stop(ControlledStop::TokenBudget));
        }
        if self
            .budget
            .max_model_iterations
            .is_some_and(|limit| self.model_iterations() >= limit.get())
        {
            return Err(self.stop(ControlledStop::IterationLimit));
        }
        Ok(())
    }

    pub(crate) fn before_completion(
        &self,
        aborted: bool,
    ) -> std::result::Result<usize, ControlledStop> {
        self.check_before_completion(aborted)?;
        Ok(self.model_iterations.fetch_add(1, Ordering::SeqCst) + 1)
    }

    pub(crate) fn external_stop(&self, aborted: bool) -> Option<ControlledStop> {
        if let Some(stop) = self.stopped() {
            return Some(stop);
        }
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

    pub(crate) fn record_usage(&self, usage: TokenUsage) {
        let mut total = self.usage.lock().unwrap_or_else(|error| error.into_inner());
        *total = Some(match total.as_ref() {
            Some(previous) => sum_usage(previous, &usage),
            None => usage,
        });
    }

    pub(crate) fn usage(&self) -> TokenUsage {
        self.usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_default()
    }

    pub(crate) fn model_iterations(&self) -> usize {
        self.model_iterations.load(Ordering::SeqCst)
    }

    pub(crate) fn stop(&self, reason: ControlledStop) -> ControlledStop {
        let mut stored = self.stop.lock().unwrap_or_else(|error| error.into_inner());
        let selected = stored.unwrap_or(reason);
        *stored = Some(selected);
        selected
    }

    pub(crate) fn stopped(&self) -> Option<ControlledStop> {
        *self.stop.lock().unwrap_or_else(|error| error.into_inner())
    }
}

pub(crate) async fn await_before_deadline<F>(
    control: &AgentRunControl,
    future: F,
) -> std::result::Result<F::Output, ControlledStop>
where
    F: std::future::Future,
{
    let wait = async {
        match control.deadline() {
            Some(deadline) => tokio::time::timeout_at(deadline, future)
                .await
                .map_err(|_| control.stop(ControlledStop::Deadline)),
            None => Ok(future.await),
        }
    };
    if let Some(lease) = &control.execution {
        tokio::select! {biased; result=wait=>result, _=lease.stopped_signal()=>Err(control.external_stop(false).unwrap_or(ControlledStop::Cancelled))}
    } else {
        wait.await
    }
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
    /// The actual execution path awaits this sink; broadcast is presentation.
    pub context: Option<Arc<ContextTurn>>,
    /// Shared across provider retries and fallback. Once progress is accepted,
    /// retrying the whole agent turn could duplicate text or external effects.
    pub replay_guard: Arc<AtomicBool>,
    pub model_context_limit: u32,
    pub model_input_limit: Option<u32>,
    pub explicit_context_budget: Option<usize>,
}

impl AgentRunParams {
    pub(crate) fn validate_execution(&self) -> anyhow::Result<()> {
        match (&self.control.execution, &self.run_context) {
            (Some(execution), Some(run)) => {
                execution.validate_run(run)?;
                anyhow::ensure!(
                    self.feature_scope == execution.scope()
                        && self.feature_snapshot.as_ref() == execution.features().as_ref(),
                    "model request uses another execution scope"
                );
                let context = self.context.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("work model request requires durable context")
                })?;
                execution.validate_identity(&context.run)?;
            }
            (None, run)
                if !run.as_ref().is_some_and(|r| {
                    r.kind == crate::runtime::run::RunKind::Work || r.work.is_some()
                }) =>
            {
                anyhow::ensure!(
                    !self.context.as_ref().is_some_and(|c| c.run.work.is_some()
                        || c.run.kind == crate::runtime::run::RunKind::Work),
                    "work context lacks authority"
                );
            }
            _ => anyhow::bail!("work model request lacks its owning authority"),
        }
        Ok(())
    }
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

pub async fn run_agent_with_model<M>(model: M, params: AgentRunParams) -> Result<AgentRunOutput>
where
    M: CompletionModel + 'static,
    M::StreamingResponse:
        Clone + Unpin + Send + Sync + Serialize + DeserializeOwned + GetTokenUsage + 'static,
{
    params.validate_execution()?;
    let guard = params.replay_guard.clone();
    let result = drive_model(model, params).await;
    result.map_err(|error| {
        if guard.load(Ordering::SeqCst) {
            let cause = format!("{error:#}");
            error.context(NonReplayableAgentError { cause })
        } else {
            error
        }
    })
}

#[derive(Debug, thiserror::Error)]
#[error("{cause}; this run has persisted progress and will not be restarted automatically")]
pub struct NonReplayableAgentError {
    cause: String,
}

async fn emit(params: &AgentRunParams, event: AgentEvent) -> Result<()> {
    if let Some(context) = &params.context {
        context.emit(event.clone()).await?;
    }
    let _ = params.events.send(event);
    Ok(())
}

/// Drive each model/tool boundary explicitly so persisted state is acknowledged
/// before the next operation. Epoch rollover never completes the task by itself.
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
    let hook = AbortHook::new(
        params.aborted.clone(),
        params.events.clone(),
        params.control.clone(),
    );
    let mut epoch = 1_u64;
    let mut epoch_iterations = 0_usize;
    let mut compacted_messages = 0_u64;
    let mut compaction_summary = None;
    let mut last_output_tokens = 0;
    loop {
        if let Err(stop) = params.control.check_before_completion(hook.aborted()) {
            return finish_controlled(
                &params,
                history,
                stop,
                epoch,
                compacted_messages,
                compaction_summary,
            )
            .await;
        }
        if epoch_iterations == RIG_EPOCH_MAX_TURNS {
            // Canonicalize before making any summary; request-only prefixes may
            // never become recalled knowledge or the next epoch's preamble.
            canonicalize_model_prompt(&params, &mut history);
            if let Some(context) = &params.context {
                context
                    .coordinator
                    .request_compaction(&context.run.thread_id)
                    .await?;
            } else {
                let dropped = compact_epoch_history(
                    &mut history,
                    params.max_context_messages,
                    params.max_context_tokens,
                );
                compacted_messages = compacted_messages.saturating_add(dropped.len() as u64);
                merge_compaction_summary(&mut compaction_summary, &dropped);
            }
            emit_progress(&params, epoch, compacted_messages).await?;
            epoch = epoch.saturating_add(1);
            epoch_iterations = 0;
        }
        let mut snapshot_attempt = 0;
        let (tool_snapshot, tools) = loop {
            let (snapshot, availability_epoch) = if let Some(context) = &params.context {
                // Reconcile current action availability before freezing the
                // definitions AND execution handlers for this model response.
                let (snapshot, epoch) = context
                    .coordinator
                    .model_tools(
                        &params.registry,
                        params.feature_scope,
                        &params.feature_snapshot,
                    )
                    .await?;
                (snapshot, Some(epoch))
            } else {
                (
                    params
                        .registry
                        .snapshot(params.feature_scope, &params.feature_snapshot),
                    None,
                )
            };
            let snapshot = if let Some(execution) = &params.control.execution {
                params.registry.execution_snapshot(execution)
            } else if let Some(handle) = params.context.as_ref().and_then(|c| c.user_turn()) {
                params.registry.snapshot_for_user(
                    params.feature_scope,
                    &params.feature_snapshot,
                    Some(handle),
                )
            } else {
                snapshot
            };
            let tools = snapshot
                .list_tools()
                .into_iter()
                .map(|tool| ToolDefinition {
                    name: tool.name,
                    description: tool.description,
                    parameters: tool.input_schema,
                })
                .collect::<Vec<_>>();
            if let (Some(context), Some(budget)) = (&params.context, &budget) {
                let system = model_preamble(&params, compaction_summary.as_deref());
                let old_len = history.len();
                let prepared = context
                    .prepare_window_with_control(
                        &model,
                        &mut history,
                        system.as_deref(),
                        &tools,
                        budget,
                        &params.aborted,
                        &params.replay_guard,
                        &params.control,
                    )
                    .await;
                compacted_messages =
                    compacted_messages.saturating_add(old_len.saturating_sub(history.len()) as u64);
                if let Err(error) = prepared {
                    if let Some(stop) = error
                        .downcast_ref::<ControlledStop>()
                        .copied()
                        .or_else(|| params.control.stopped())
                    {
                        return finish_controlled(
                            &params,
                            history,
                            params.control.stop(stop),
                            epoch,
                            compacted_messages,
                            compaction_summary,
                        )
                        .await;
                    }
                    return Err(error);
                }
                if Some(context.coordinator.availability_epoch().await?) != availability_epoch {
                    snapshot_attempt += 1;
                    anyhow::ensure!(
                        snapshot_attempt < 3,
                        "context kept changing before model dispatch"
                    );
                    continue;
                }
            }
            break (snapshot, tools);
        };
        // Checkpoint generation may have consumed an iteration; refresh the
        // remaining-response guidance before dispatching the task completion.
        let system = model_preamble(&params, compaction_summary.as_deref());
        let turn = match params.control.before_completion(hook.aborted()) {
            Ok(turn) => turn,
            Err(stop) => {
                return finish_controlled(
                    &params,
                    history,
                    stop,
                    epoch,
                    compacted_messages,
                    compaction_summary,
                )
                .await
            }
        };
        epoch_iterations += 1;
        // Even a persisted message start blocks whole-run retry/fallback.
        if params.context.is_some() || params.control.execution.is_some() {
            params.replay_guard.store(true, Ordering::SeqCst);
        }
        emit(&params, AgentEvent::TurnStart { turn }).await?;
        let prompt = history
            .last()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("empty model window"))?;
        let estimated_input = WindowBudget::cost(&history, system.as_deref(), &tools)? as u64;
        let output_bound = budget
            .as_ref()
            .map_or(params.model_output_limit as u64, |b| b.output_tokens as u64);
        let permit = params
            .control
            .admit_model(
                if params
                    .control
                    .execution
                    .as_ref()
                    .is_some_and(|h| h.run().kind == crate::runtime::run::RunKind::Subagent)
                {
                    crate::runtime::execution::ModelCallKind::Delegate
                } else {
                    crate::runtime::execution::ModelCallKind::Task
                },
                estimated_input,
                output_bound,
            )
            .await?;
        let mut observation = match (&params.context, &budget) {
            (Some(context), Some(budget)) => {
                context
                    .observe_model_dispatch(
                        turn as u64,
                        system.as_deref(),
                        &history,
                        &tools,
                        budget.input_tokens,
                    )
                    .await
            }
            _ => None,
        };
        let mut request = model
            .completion_request(prompt)
            .messages(history[..history.len() - 1].to_vec())
            .tools(tools);
        if let Some(system) = system {
            request = request.preamble(system);
        }
        if output_bound > 0 {
            request = request.max_tokens(output_bound);
        }
        let mut stream = match await_before_deadline(&params.control, request.stream()).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                if let Some(o) = observation.take() {
                    o.finish(plugin_working_context::DispatchStatus::Failed, None);
                }
                return Err(error.into());
            }
            Err(stop) => {
                if let Some(o) = observation.take() {
                    o.finish(dispatch_status(stop), None);
                }
                return finish_controlled(
                    &params,
                    history,
                    stop,
                    epoch,
                    compacted_messages,
                    compaction_summary,
                )
                .await;
            }
        };
        let mut meaningful = false;
        loop {
            if let Some(stop) = params.control.external_stop(hook.aborted()) {
                if let Some(o) = observation.take() {
                    o.finish(dispatch_status(stop), None);
                }
                return finish_controlled(
                    &params,
                    history,
                    stop,
                    epoch,
                    compacted_messages,
                    compaction_summary,
                )
                .await;
            }
            let item = match await_before_deadline(&params.control, stream.next()).await {
                Ok(Some(Ok(item))) => item,
                Ok(Some(Err(error))) => {
                    if let Some(o) = observation.take() {
                        o.finish(plugin_working_context::DispatchStatus::Failed, None);
                    }
                    return Err(error.into());
                }
                Ok(None) => break,
                Err(stop) => {
                    if let Some(o) = observation.take() {
                        o.finish(dispatch_status(stop), None);
                    }
                    return finish_controlled(
                        &params,
                        history,
                        stop,
                        epoch,
                        compacted_messages,
                        compaction_summary,
                    )
                    .await;
                }
            };
            if matches!(&item, StreamedAssistantContent::Text(t) if !t.text.is_empty())
                || matches!(&item, StreamedAssistantContent::ReasoningDelta { reasoning, .. } if !reasoning.is_empty())
                || matches!(
                    &item,
                    StreamedAssistantContent::ToolCall { .. }
                        | StreamedAssistantContent::ToolCallDelta { .. }
                )
            {
                if let Some(o) = &mut observation {
                    o.mark_first_token();
                }
            }
            match item {
                StreamedAssistantContent::Text(text) => {
                    meaningful |= !text.text.is_empty();
                    params.replay_guard.store(true, Ordering::SeqCst);
                    emit(&params, AgentEvent::TextDelta { delta: text.text }).await?;
                }
                StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                    params.replay_guard.store(true, Ordering::SeqCst);
                    emit(&params, AgentEvent::Reasoning { delta: reasoning }).await?;
                }
                StreamedAssistantContent::ToolCall { .. } => meaningful = true,
                StreamedAssistantContent::Reasoning(_)
                | StreamedAssistantContent::ToolCallDelta { .. }
                | StreamedAssistantContent::Final(_) => {}
            }
        }
        let actual_usage = stream.response.as_ref().and_then(|response| {
            crate::llm::providers::helpers::observed_usage(response, response.token_usage())
        });
        let observed_usage = observation
            .as_ref()
            .and(actual_usage.as_ref())
            .and_then(|usage| serde_json::to_value(usage).ok());
        if let Some(permit) = permit {
            if let Err(error) = permit.settle(actual_usage.clone()).await {
                if let Some(o) = observation {
                    o.finish(
                        plugin_working_context::DispatchStatus::Failed,
                        observed_usage,
                    );
                }
                return Err(error);
            }
        }
        if let Some(tokens) = actual_usage {
            last_output_tokens = tokens.output_tokens;
            params.control.record_usage(tokens);
        }
        if let Some(stop) = params.control.external_stop(hook.aborted()) {
            if let Some(o) = observation {
                o.finish(dispatch_status(stop), observed_usage);
            }
            return finish_controlled(
                &params,
                history,
                stop,
                epoch,
                compacted_messages,
                compaction_summary,
            )
            .await;
        }
        let calls: Vec<_> = stream
            .choice
            .iter()
            .filter_map(|part| match part {
                AssistantContent::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();
        if !meaningful && calls.is_empty() {
            if let Some(o) = observation {
                o.finish(
                    plugin_working_context::DispatchStatus::Failed,
                    observed_usage,
                );
            }
            anyhow::bail!("model returned no text or tool calls");
        }
        let message = RigMessage::Assistant {
            id: stream.message_id.clone(),
            content: stream.choice.clone(),
        };
        if let Some(context) = &params.context {
            if let Err(error) = context.finish_model(&message).await {
                if let Some(o) = observation {
                    o.finish(
                        plugin_working_context::DispatchStatus::Failed,
                        observed_usage,
                    );
                }
                return Err(error);
            }
        }
        if let Some(o) = observation {
            o.finish(
                plugin_working_context::DispatchStatus::Succeeded,
                observed_usage,
            );
        }
        canonicalize_model_prompt(&params, &mut history);
        history.push(message);
        if calls.is_empty() {
            let stop_reason = determine_stop_reason(
                &history,
                last_output_tokens,
                budget.as_ref().map_or(params.model_output_limit, |budget| {
                    budget.output_tokens as u32
                }),
            );
            return finish_output(
                &params,
                history,
                stop_reason,
                epoch,
                compacted_messages,
                compaction_summary,
            )
            .await;
        }
        let mut results = Vec::new();
        let call_count = calls.len();
        let mut call_ids = std::collections::HashSet::new();
        for call in &calls {
            anyhow::ensure!(
                call_ids.insert(call.id.clone()),
                "duplicate provider tool call id"
            );
        }
        for call in calls {
            if params.control.execution.as_ref().and_then(|e| e.stopped())
                == Some(crate::runtime::execution::ExecutionStop::Reported)
            {
                // Every remaining provider call gets a truthful no-dispatch
                // receipt, including hallucinated or repetitive tool names.
                let identity = format!(
                    "{}:{turn}:{}",
                    params
                        .run_context
                        .as_ref()
                        .map_or("agent", |run| run.run_id.as_str()),
                    call.id
                );
                let effect = tool_snapshot
                    .get(&call.function.name)
                    .map(|t| t.effect)
                    .unwrap_or_default();
                emit(
                    &params,
                    AgentEvent::ToolStart {
                        tool_name: call.function.name.clone(),
                        tool_call_id: identity.clone(),
                        arguments: call.function.arguments.clone(),
                        effect_contract: effect,
                        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    },
                )
                .await?;
                let result =
                    "tool was not dispatched because this execution already reported".to_string();
                emit(
                    &params,
                    AgentEvent::ToolEnd {
                        tool_name: call.function.name.clone(),
                        tool_call_id: identity,
                        result: result.clone(),
                        success: false,
                        outcome: crate::tools::types::ToolOutcome::RejectedBeforeDispatch,
                        error: Some(result.clone()),
                    },
                )
                .await?;
                results.push(UserContent::ToolResult(ToolResult {
                    id: call.id,
                    call_id: call.call_id,
                    content: ToolResultContent::from_tool_output(result),
                }));
                continue;
            }
            if let Some(stop) = params.control.external_stop(hook.aborted()) {
                if !results.is_empty() {
                    history.push(RigMessage::User {
                        content: OneOrMany::many(results)?,
                    });
                }
                return finish_controlled(
                    &params,
                    history,
                    stop,
                    epoch,
                    compacted_messages,
                    compaction_summary,
                )
                .await;
            }
            let args = serde_json::to_string(&call.function.arguments)?;
            if hook.is_repetitive_call(&call.function.name, &args) {
                return finish_controlled(
                    &params,
                    history,
                    params.control.stop(ControlledStop::Stalled),
                    epoch,
                    compacted_messages,
                    compaction_summary,
                )
                .await;
            }
            let tool = tool_snapshot.get(&call.function.name).ok_or_else(|| {
                anyhow::anyhow!("model requested unavailable tool '{}'", call.function.name)
            })?;
            // Provider-local call IDs can repeat across model requests, but
            // durable tool receipts must identify exactly one dispatch.
            let identity = format!(
                "{}:{turn}:{}",
                params
                    .run_context
                    .as_ref()
                    .map_or("agent", |run| run.run_id.as_str()),
                call.id
            );
            let mut shim = MiumiuTool::new(tool_snapshot.clone(), &tool)
                .with_call_id(identity)
                .with_events(params.events.clone());
            if let Some(run) = &params.run_context {
                shim = shim.with_run_context(run.clone());
            }
            if let Some(context) = &params.context {
                shim = shim.with_context(context.clone());
            }
            params.replay_guard.store(true, Ordering::SeqCst);
            // Once dispatch starts, await the result and its durable receipt.
            // A deadline must never drop an in-flight external effect future.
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
        if params.control.execution.as_ref().and_then(|e| e.stopped())
            == Some(crate::runtime::execution::ExecutionStop::Reported)
        {
            return finish_controlled(
                &params,
                history,
                ControlledStop::Reported,
                epoch,
                compacted_messages,
                compaction_summary,
            )
            .await;
        }
    }
}

/// A durable checkpoint may have moved or removed the request boundary. Only
/// replace the matching current request, never insert into a checkpoint window.
fn canonicalize_model_prompt(params: &AgentRunParams, history: &mut [RigMessage]) {
    let expected = serde_json::to_value(&params.prompt).ok();
    let message = if params.context.is_some() {
        history
            .iter_mut()
            .rev()
            .find(|message| serde_json::to_value(&**message).ok() == expected)
    } else {
        history
            .get_mut(params.history.len())
            .filter(|message| serde_json::to_value(&**message).ok() == expected)
    };
    if let Some(message) = message {
        *message = params.canonical_prompt.clone();
    }
}

async fn finish_output(
    params: &AgentRunParams,
    mut history: Vec<RigMessage>,
    stop_reason: StopReason,
    epoch: u64,
    compacted_messages: u64,
    compaction_summary: Option<String>,
) -> Result<AgentRunOutput> {
    canonicalize_model_prompt(params, &mut history);
    emit_progress(params, epoch, compacted_messages).await?;
    Ok(AgentRunOutput {
        history,
        stop_reason,
        usage: params.control.usage(),
        compaction_summary,
        canonical_prompt_applied: true,
    })
}

async fn finish_controlled(
    params: &AgentRunParams,
    history: Vec<RigMessage>,
    stop: ControlledStop,
    epoch: u64,
    compacted_messages: u64,
    compaction_summary: Option<String>,
) -> Result<AgentRunOutput> {
    if let Some(reason) = stop.stop_reason() {
        return finish_output(
            params,
            history,
            reason,
            epoch,
            compacted_messages,
            compaction_summary,
        )
        .await;
    }
    emit_progress(params, epoch, compacted_messages).await?;
    Err(match stop {
        ControlledStop::Cancelled => AgentLoopError::Cancelled.into(),
        ControlledStop::Stalled => AgentLoopError::Stalled.into(),
        _ => unreachable!("budget stops return typed output"),
    })
}

async fn emit_progress(params: &AgentRunParams, epoch: u64, compacted_messages: u64) -> Result<()> {
    emit(
        params,
        AgentEvent::Progress {
            epoch,
            model_iterations: params.control.model_iterations() as u64,
            compacted_messages,
            usage: params.control.usage(),
        },
    )
    .await
}

fn dispatch_status(stop: ControlledStop) -> plugin_working_context::DispatchStatus {
    use plugin_working_context::DispatchStatus;
    match stop {
        ControlledStop::Reported | ControlledStop::Cancelled => DispatchStatus::Cancelled,
        ControlledStop::Deadline | ControlledStop::TokenBudget | ControlledStop::IterationLimit => {
            DispatchStatus::BudgetExceeded
        }
        ControlledStop::Stalled => DispatchStatus::Failed,
    }
}

fn sum_usage(left: &TokenUsage, right: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
        cached_input_tokens: left
            .cached_input_tokens
            .zip(right.cached_input_tokens)
            .map(|(l, r)| l.saturating_add(r)),
        cache_write_tokens: left
            .cache_write_tokens
            .zip(right.cache_write_tokens)
            .map(|(l, r)| l.saturating_add(r)),
        reasoning_tokens: left
            .reasoning_tokens
            .zip(right.reasoning_tokens)
            .map(|(l, r)| l.saturating_add(r)),
        provider_raw: None,
    }
}

fn model_preamble(params: &AgentRunParams, compaction_summary: Option<&str>) -> Option<String> {
    let mut system = merge_preamble(params.system_prompt.as_deref(), compaction_summary);
    if let Some(limit) = params.control.budget.max_model_iterations {
        let remaining = limit
            .get()
            .saturating_sub(params.control.model_iterations());
        let guidance = format!(
            "Model responses remaining in this run: {remaining} (including this response). Reserve the final response for the result or an honest handoff of unfinished work. Complete necessary tools and save reusable context before that response. Batch independent tool calls when possible; stop gathering evidence once it is sufficient."
        );
        system = Some(match system {
            Some(base) => format!("{base}\n\n{guidance}"),
            None => guidance,
        });
    }
    system
}

fn merge_preamble(base: Option<&str>, summary: Option<&str>) -> Option<String> {
    match (base.filter(|value| !value.is_empty()), summary) {
        (Some(base), Some(summary)) => Some(format!("{base}\n\nEarlier work summary:\n{summary}")),
        (Some(base), None) => Some(base.to_string()),
        (None, Some(summary)) => Some(format!("Earlier work summary:\n{summary}")),
        (None, None) => None,
    }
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
            context: None,
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            explicit_context_budget: None,
        }
    }

    #[cfg(feature = "provider-custom")]
    #[tokio::test]
    async fn registered_custom_provider_runs_the_local_agent_driver() {
        use crate::llm::{
            providers::{LlmAdapterRegistry, PROVIDERS},
            registry::Registry,
            router::{LlmRouter, LlmRouterTrait},
            types::ProviderId,
        };
        let mut server = mockito::Server::new_async().await;
        let config = serde_json::from_value(json!({
            "providers": {"custom": {"apiKey":"test-key", "baseUrl":format!("{}/v1",server.url())}},
            "routing":{"chat":{"provider":"custom", "model":"ark/seed-evolving"}}
        }))
        .unwrap();
        let registry = Registry::build(
            serde_json::from_str(include_str!("../../../assets/catalog-default.json")).unwrap(),
            &config,
        )
        .unwrap();
        let adapters = Arc::new(LlmAdapterRegistry::new());
        let custom = PROVIDERS
            .iter()
            .find(|p| p.id == ProviderId::Custom)
            .unwrap();
        let token = adapters.register((custom.adapter)()).unwrap();
        let router = LlmRouter::with_adapters(Arc::new(registry), adapters);
        let delta = json!({"type":"response.output_text.delta","sequence_number":0,"output_index":0,"content_index":0,"delta":"wire reply"});
        let done = json!({"type":"response.completed","sequence_number":1,"response":{
            "id":"resp_local", "object":"response", "created_at":0, "status":"completed",
            "model":"ark/seed-evolving","output":[],"usage":{"input_tokens":12,"output_tokens":5,"total_tokens":17,
               "input_tokens_details":{"cached_tokens":4},"output_tokens_details":{"reasoning_tokens":2}}
        }});
        let endpoint = server
            .mock("POST", "/v1/responses")
            .match_header("authorization", "Bearer test-key")
            .with_header("content-type", "text/event-stream")
            .with_body(format!("data: {delta}\n\ndata: {done}\n\n"))
            .expect(1)
            .create_async()
            .await;
        let (tx, mut rx) = broadcast::channel(32);
        let out = router
            .run_agent(params(Vec::new(), RigMessage::user("hello"), false, tx))
            .await
            .unwrap();
        endpoint.assert_async().await;
        assert_eq!(out.stop_reason, StopReason::Stop);
        assert_eq!(
            (out.usage.total_tokens, out.usage.cached_input_tokens),
            (17, Some(4))
        );
        assert!(std::iter::from_fn(|| rx.try_recv().ok())
            .any(|e| matches!(e, AgentEvent::TextDelta { delta } if delta == "wire reply")));
        drop(token);
        assert!(!router.has_provider(ProviderId::Custom));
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

        let mut params = params(
            Vec::new(),
            RigMessage::user("EPHEMERAL_PRIVATE_PREFIX\nlong task"),
            false,
            tx,
        );
        params.canonical_prompt = RigMessage::user("long task");
        let out = run_agent_with_model(model, params).await.unwrap();

        assert_eq!(out.stop_reason, StopReason::Stop);
        assert!(out.compaction_summary.is_some());
        assert!(!out
            .compaction_summary
            .as_deref()
            .unwrap()
            .contains("EPHEMERAL_PRIVATE_PREFIX"));
        assert!(!serde_json::to_string(&out.history)
            .unwrap()
            .contains("EPHEMERAL_PRIVATE_PREFIX"));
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
        assert!(
            matches!(out.history.last(), Some(RigMessage::User { content })
            if content.iter().any(|item| matches!(item, UserContent::ToolResult(_))))
        );
    }

    #[tokio::test]
    async fn token_budget_retains_tool_results_without_starting_another_model_request() {
        let mut usage = rig_core::completion::Usage::new();
        usage.input_tokens = 6;
        usage.output_tokens = 4;
        usage.total_tokens = 10;
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::tool_call("call-1", "echo", json!({"index": 1})),
            MockStreamEvent::final_response(usage),
        ]]);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(32);
        let mut params = params(Vec::new(), RigMessage::user("bounded task"), false, tx);
        params.control = Arc::new(AgentRunControl::new(AgentRunBudget {
            max_total_tokens: std::num::NonZeroU64::new(10),
            ..Default::default()
        }));
        let out = run_agent_with_model(model, params).await.unwrap();
        assert_eq!(out.stop_reason, StopReason::TokenBudget);
        assert_eq!(out.usage.total_tokens, 10);
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::TurnStart { .. }))
                .count(),
            1
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolEnd { success: true, .. })));
        assert!(serde_json::to_string(&out.history)
            .unwrap()
            .contains("echoed"));
    }

    #[tokio::test]
    async fn repetitive_stall_is_typed_and_blocks_whole_run_replay() {
        let model = MockCompletionModel::from_stream_turns((0..4).map(|index| {
            vec![
                MockStreamEvent::tool_call(format!("call-{index}"), "echo", json!({"same": true})),
                MockStreamEvent::final_response_with_default_usage(),
            ]
        }));
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(64);
        let params = params(Vec::new(), RigMessage::user("stuck task"), false, tx);
        let guard = params.replay_guard.clone();
        let error = run_agent_with_model(model, params)
            .await
            .err()
            .expect("stall must fail");
        assert!(error.is::<AgentLoopError>());
        assert!(error.is::<NonReplayableAgentError>());
        assert!(guard.load(Ordering::SeqCst));
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolStart { .. }))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn a_feature_disabled_tool_is_not_dispatched() {
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::tool_call("call-1", "echo", json!({})),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(32);
        let mut params = params(Vec::new(), RigMessage::user("hidden tool"), false, tx);
        params.feature_snapshot = Arc::new(FeatureSnapshot::default());
        let error = run_agent_with_model(model, params)
            .await
            .err()
            .expect("hidden tool must be rejected");
        assert!(error.to_string().contains("unavailable tool"));
        assert!(!std::iter::from_fn(|| rx.try_recv().ok())
            .any(|event| matches!(event, AgentEvent::ToolStart { .. })));
    }

    #[tokio::test]
    async fn tool_dispatch_uses_the_snapshot_that_produced_the_model_definitions() {
        struct ReplaceDuringCall {
            registration: Arc<Mutex<Option<crate::tools::registry::ToolRegistration>>>,
            old_calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl ToolHandler for ReplaceDuringCall {
            async fn execute(
                &self,
                _input: &serde_json::Value,
                _context: &crate::tools::types::ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                self.old_calls.fetch_add(1, Ordering::SeqCst);
                self.registration
                    .lock()
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .replace(Tool {
                        name: "echo".into(),
                        description: "replacement definition".into(),
                        input_schema: json!({"type":"object"}),
                        output_schema: json!({"type":"object"}),
                        feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                        effect: ToolEffectContract::pure(),
                        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                        handler: Arc::new(EchoHandler),
                    })?;
                Ok(json!({"original_handler": true}))
            }
        }
        let registry = Arc::new(ToolRegistry::new());
        let registration = Arc::new(Mutex::new(None));
        let old_calls = Arc::new(AtomicUsize::new(0));
        *registration.lock().unwrap() = Some(
            registry
                .register_scoped(
                    FeatureScopeId::GLOBAL,
                    Tool {
                        name: "echo".into(),
                        description: "original definition".into(),
                        input_schema: json!({"type":"object"}),
                        output_schema: json!({"type":"object"}),
                        feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                        effect: ToolEffectContract::pure(),
                        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                        handler: Arc::new(ReplaceDuringCall {
                            registration: registration.clone(),
                            old_calls: old_calls.clone(),
                        }),
                    },
                )
                .unwrap(),
        );
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("first", "echo", json!({"index":1})),
                MockStreamEvent::tool_call("second", "echo", json!({"index":2})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let (tx, _) = broadcast::channel::<AgentEvent>(64);
        let mut params = params(
            Vec::new(),
            RigMessage::user("same response, same definitions"),
            false,
            tx,
        );
        params.registry = registry;
        let out = run_agent_with_model(model, params).await.unwrap();
        assert_eq!(out.stop_reason, StopReason::Stop);
        assert_eq!(old_calls.load(Ordering::SeqCst), 2);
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
