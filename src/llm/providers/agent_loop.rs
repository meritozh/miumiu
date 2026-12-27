//! Model/tool driver with awaited history boundaries before dispatch and reuse.

#[cfg(test)]
mod prefix;
mod request;
mod tools;
pub(crate) use request::{FrozenStep, ModelBinding, RouteChanged};

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{ensure, Result};
use futures::StreamExt;
use miumiu_contracts::llm::ReasoningEffort;
use miumiu_contracts::model::{
    AssistantContent, ModelClient, ModelError, ModelMessage, ModelRequest, ModelResponse,
    ModelStreamEvent, ModelToolCall, ModelToolDefinition,
};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, AgentRunBudget, TokenUsage};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::llm::types::StopReason;
use crate::runtime::context::{ContextTurn, WindowBudget};
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlledStop {
    Reported,
    Cancelled,
    Stalled,
    IterationLimit,
    TokenBudget,
    Deadline,
}

impl From<crate::runtime::execution::ExecutionStop> for ControlledStop {
    fn from(stop: crate::runtime::execution::ExecutionStop) -> Self {
        match stop {
            crate::runtime::execution::ExecutionStop::Reported => Self::Reported,
            crate::runtime::execution::ExecutionStop::Budget => Self::TokenBudget,
            _ => Self::Cancelled,
        }
    }
}

enum Response {
    Complete,
    RunTools(Vec<ModelToolCall>),
}

impl Response {
    fn classify(content: &[AssistantContent], has_text: bool) -> Result<Self> {
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        for part in content {
            if let AssistantContent::ToolCall(call) = part {
                let cid = call.correlation_id().to_owned();
                ensure!(
                    !cid.trim().is_empty() && ids.insert(cid),
                    "missing or duplicate provider tool call id"
                );
                calls.push(call.clone());
            }
        }
        if calls.is_empty() {
            ensure!(
                has_text
                    || content.iter().any(|c| {
                        matches!(c, AssistantContent::Text { text } if !text.trim().is_empty())
                    }),
                "model returned no answer or tool calls"
            );
            Ok(Self::Complete)
        } else {
            Ok(Self::RunTools(calls))
        }
    }

    fn calls(&self) -> &[ModelToolCall] {
        match self {
            Self::Complete => &[],
            Self::RunTools(calls) => calls,
        }
    }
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
    /// What the agent calls of the turn's tools spent, charged back as each
    /// returned.
    children: Mutex<ChildSpend>,
}

/// What a turn's agent calls spent: their model calls and tokens, each
/// `None` once a call's was unknown.
#[derive(Debug, Clone, Copy)]
struct ChildSpend {
    calls: Option<u64>,
    tokens: Option<u64>,
}

impl std::fmt::Debug for AgentRunControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRunControl")
            .field("budget", &self.budget)
            .field("model_iterations", &self.model_iterations())
            .field("children", &self.children())
            .finish_non_exhaustive()
    }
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
            children: Mutex::new(ChildSpend { calls: Some(0), tokens: Some(0) }),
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
        request_id: Option<String>,
    ) -> anyhow::Result<Option<crate::runtime::execution::ModelPermit>> {
        let Some(execution) = &self.execution else {
            return Ok(None);
        };
        let permit = match request_id {
            Some(id) => execution.reserve_call(id, kind, input, output).await?,
            None => {
                execution
                    .model_call(self.model_iterations(), kind, input, output)
                    .await?
            }
        };
        Ok(Some(permit))
    }

    /// Check a model boundary without consuming an iteration. Checkpoint
    /// generation uses the same policy as ordinary task completions.
    pub(crate) fn check_before_completion(
        &self,
        aborted: bool,
    ) -> std::result::Result<(), ControlledStop> {
        if let Some(stop) = self.execution.as_ref().and_then(|e| e.stopped()) {
            return Err(self.stop(stop.into()));
        }
        if let Some(stop) = self.external_stop(aborted) {
            return Err(stop);
        }
        if self
            .budget
            .max_total_tokens
            .is_some_and(|limit| self.charged_tokens() >= limit.get())
        {
            return Err(self.stop(ControlledStop::TokenBudget));
        }
        if self
            .budget
            .max_model_iterations
            .is_some_and(|limit| self.charged_calls() >= limit.get())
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

    /// Charges the turn with what one of its agent calls spent, `None` where
    /// that is unknown: the turn's limits count the call's model calls and
    /// tokens from now on, and an unknown count leaves the turn nothing of
    /// the limit it bounds, so a turn under that limit stops at its next
    /// model step.
    pub(crate) fn charge_child(&self, calls: Option<u64>, tokens: Option<u64>) {
        let mut spent = self.children.lock().unwrap_or_else(|error| error.into_inner());
        spent.calls = spent.calls.zip(calls).and_then(|(a, b)| a.checked_add(b));
        spent.tokens = spent.tokens.zip(tokens).and_then(|(a, b)| a.checked_add(b));
    }

    /// What an agent call the turn's tools make may spend: what is left of
    /// each of the turn's limits after its own model calls and the spend of
    /// its earlier calls, less the one model call the turn keeps for the
    /// response that brings the call's result to the owner. A turn that
    /// stopped, or has nothing left of a limit to give, leaves the call
    /// nothing: the stop that says why, since a call given no ceiling would
    /// run unbounded.
    pub(crate) fn child_budget(&self) -> std::result::Result<AgentRunBudget, ControlledStop> {
        if let Some(stop) = self.stopped() {
            return Err(stop);
        }
        let calls = self
            .budget
            .max_model_iterations
            .map(|limit| {
                let left = limit.get().saturating_sub(self.charged_calls());
                std::num::NonZeroUsize::new(left.saturating_sub(1)).ok_or(ControlledStop::IterationLimit)
            })
            .transpose()?;
        let tokens = self
            .budget
            .max_total_tokens
            .map(|limit| {
                std::num::NonZeroU64::new(limit.get().saturating_sub(self.charged_tokens()))
                    .ok_or(ControlledStop::TokenBudget)
            })
            .transpose()?;
        let duration = self
            .deadline()
            .map(|deadline| {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                (!left.is_zero()).then_some(left).ok_or(ControlledStop::Deadline)
            })
            .transpose()?;
        Ok(AgentRunBudget {
            max_model_iterations: calls,
            max_total_tokens: tokens,
            max_duration: duration,
        })
    }

    fn children(&self) -> ChildSpend {
        *self.children.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The tokens the turn's limit counts: its own and its agent calls'.
    fn charged_tokens(&self) -> u64 {
        let children = self.children().tokens.unwrap_or(u64::MAX);
        self.usage().total_tokens.saturating_add(children)
    }

    /// The model calls the turn's limit counts: its own and its agent calls'.
    fn charged_calls(&self) -> usize {
        let children = self
            .children()
            .calls
            .and_then(|calls| usize::try_from(calls).ok())
            .unwrap_or(usize::MAX);
        self.model_iterations().saturating_add(children)
    }
    pub(crate) fn output_bound(
        &self,
        input: u64,
        requested: u64,
    ) -> std::result::Result<u64, ControlledStop> {
        let Some(limit) = self.budget.max_total_tokens else {
            return Ok(requested);
        };
        // WindowBudget::cost estimates two bytes per input token. A hard
        // cap reserves a full token per serialized byte, including framing.
        let left = limit
            .get()
            .saturating_sub(self.charged_tokens())
            .saturating_sub(input.saturating_mul(2));
        if left == 0 {
            return Err(self.stop(ControlledStop::TokenBudget));
        }
        Ok(if requested == 0 {
            left
        } else {
            requested.min(left)
        })
    }
    pub(crate) fn require_reported_usage(&self, usage: Option<&TokenUsage>) -> Result<()> {
        if self.budget.max_total_tokens.is_some() && usage.is_none() {
            self.stop(ControlledStop::TokenBudget);
            anyhow::bail!("provider usage unknown for a token-limited run");
        }
        Ok(())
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
    aborted: &AtomicBool,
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
    let stopped = async {
        loop {
            if let Some(reason) = control.external_stop(aborted.load(Ordering::SeqCst)) {
                break reason;
            }
            if let Some(reason) = control.execution.as_ref().and_then(|e| e.stopped()) {
                break control.stop(reason.into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::select! {biased; reason=stopped=>Err(reason), result=wait=>result}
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
    /// Tracks recent (tool_name, args) pairs for repetitive-call detection.
    /// We keep a rolling window of the last N calls.
    recent_calls: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

/// Maximum number of identical (tool, args) calls before we break the loop.
const MAX_IDENTICAL_CALLS: usize = 3;
/// Window size for tracking recent tool calls.
const RECENT_CALLS_WINDOW: usize = 16;

impl AbortHook {
    fn new(aborted: Arc<AtomicBool>) -> Self {
        Self {
            aborted,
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

/// Inputs for one agent turn. `history` uses canonical `ModelMessage`; the model
/// is supplied separately as a trait object so routing and testing stay decoupled.
#[derive(Clone)]
pub struct AgentRunParams {
    pub(crate) binding: Option<ModelBinding>,
    pub(crate) continuation: Option<RouteChanged>,
    pub system_prompt: Option<String>,
    pub(crate) compaction_summary: Option<String>,
    pub history: Vec<ModelMessage>,
    pub prompt: ModelMessage,
    pub canonical_prompt: ModelMessage,
    pub registry: Arc<ToolRegistry>,
    pub(crate) control: Arc<AgentRunControl>,
    pub max_context_messages: usize,
    pub aborted: Arc<AtomicBool>,
    pub events: broadcast::Sender<AgentEvent>,
    /// Model's max output tokens (from catalog). 0 = unknown.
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
    pub model_id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub supports_reasoning: bool,
}

impl AgentRunParams {
    fn cache_scope(&self) -> Result<Option<[u8; 32]>> {
        let context = self.context.as_deref();
        let Some(run) = context.map(|c| &c.run).or(self.run_context.as_ref()) else {
            return Ok(None);
        };
        let root = match context {
            Some(c) if run.parent_run_id.is_some() => c.coordinator.runtime.root_session(&run.session_id),
            _ => run.session_id.clone(),
        };
        let epoch = context.map(|c| (c.coordinator.database.era_id(), c.window_epoch.load(Ordering::SeqCst)));
        let mut scope = blake3::Hasher::new();
        serde_json::to_writer(&mut scope, &(epoch, root, &run.profile_id, run.profile_revision, &run.feature_digest))?;
        Ok(Some(*scope.finalize().as_bytes()))
    }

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
    /// this for the next turn.
    pub history: Vec<ModelMessage>,
    pub stop_reason: StopReason,
    pub usage: TokenUsage,
    pub compaction_summary: Option<String>,
}

pub async fn run_agent_with_model(
    model: impl ModelClient + 'static,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    run_agent_turn(Arc::new(model), params).await
}

pub(crate) async fn run_agent_turn(
    model: Arc<dyn ModelClient>,
    params: AgentRunParams,
) -> Result<AgentRunOutput> {
    params.validate_execution()?;
    let guard = params.replay_guard.clone();
    BoundTurn::run(model, params).await.map_err(|error| {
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

/// Model steps a window takes before the turn asks for a checkpoint.
const CHECKPOINT_STEPS: usize = 32;

/// Where a turn stands between steps. Each step consumes the state it advances and
/// returns the next one: an error drops the turn with its state, and cancellation
/// drops the whole future, so a failed or cancelled step is never dispatched again.
enum TurnState {
    Model(RouteChanged),
    Tools {
        cursor: RouteChanged,
        snapshot: crate::tools::registry::ToolSetSnapshot,
        calls: Vec<ModelToolCall>,
        ids: Vec<String>,
    },
    Finished(AgentRunOutput),
}

/// The builtin loop: one live turn bound to its model, advanced one host-authorized
/// model or tool step at a time. An error ends the turn.
struct BoundTurn {
    model: Arc<dyn ModelClient>,
    params: AgentRunParams,
    budget: Option<WindowBudget>,
    hook: AbortHook,
    cache_scope: Option<[u8; 32]>,
}

impl BoundTurn {
    /// Drive each model/tool boundary explicitly so persisted state is acknowledged
    /// before the next operation. Epoch rollover never completes the task by itself.
    /// Each step's future is boxed: a model step's is large, and inlined into every
    /// caller's future it overflows a worker thread's stack in debug builds.
    async fn run(model: Arc<dyn ModelClient>, params: AgentRunParams) -> Result<AgentRunOutput> {
        let (turn, cursor) = Self::bind(model, params)?;
        let mut state = TurnState::Model(cursor);
        loop {
            state = match state {
                TurnState::Model(cursor) => {
                    let checkpoint = cursor.epoch_iterations >= CHECKPOINT_STEPS;
                    Box::pin(turn.model_step(cursor, checkpoint)).await?
                }
                TurnState::Tools {
                    cursor,
                    snapshot,
                    calls,
                    ids,
                } => Box::pin(turn.tool_step(cursor, snapshot, calls, ids)).await?,
                TurnState::Finished(output) => return Ok(output),
            };
        }
    }

    /// Binds the turn to its model at its first model step, or at the step a route
    /// change left.
    fn bind(
        model: Arc<dyn ModelClient>,
        mut params: AgentRunParams,
    ) -> Result<(Self, RouteChanged)> {
        let budget = if params.context.is_some() {
            Some(WindowBudget::resolve(
                params.model_context_limit,
                params.model_input_limit,
                params.model_output_limit,
                None,
            )?)
        } else {
            None
        };
        let mut cursor = params.continuation.take().unwrap_or_else(|| {
            let mut history = params.history.clone();
            history.push(params.prompt.clone());
            RouteChanged {
                history,
                history_len: params.history.len(),
                budget_notice: None,
                epoch: 1,
                epoch_iterations: 0,
                compacted_messages: 0,
                compaction_summary: params.compaction_summary.take(),
                last_output_tokens: 0,
                recent_calls: Vec::new(),
            }
        });
        let hook = AbortHook::new(params.aborted.clone());
        *hook.recent_calls.lock().unwrap_or_else(|e| e.into_inner()) =
            std::mem::take(&mut cursor.recent_calls);
        let turn = Self {
            cache_scope: params.cache_scope()?,
            model,
            params,
            budget,
            hook,
        };
        Ok((turn, cursor))
    }

    /// Executes only the batch frozen for this response, under its original authority.
    async fn tool_step(
        &self,
        mut cursor: RouteChanged,
        snapshot: crate::tools::registry::ToolSetSnapshot,
        calls: Vec<ModelToolCall>,
        ids: Vec<String>,
    ) -> Result<TurnState> {
        let results = tools::run(
            &self.params,
            &snapshot,
            &self.hook,
            self.budget.as_ref(),
            &calls,
            &ids,
        )
        .await?;
        cursor.history.push(ModelMessage::User { content: results });
        let reported = self
            .params
            .control
            .execution
            .as_ref()
            .and_then(|e| e.stopped())
            == Some(crate::runtime::execution::ExecutionStop::Reported);
        if reported {
            return cursor
                .finish(&self.params, ControlledStop::Reported)
                .await
                .map(TurnState::Finished);
        }
        Ok(TurnState::Model(cursor))
    }

    /// Starts one admitted model step, optionally checkpointing the window first.
    async fn model_step(&self, mut cursor: RouteChanged, checkpoint: bool) -> Result<TurnState> {
        let params = &self.params;
        let budget = &self.budget;
        let model = &self.model;
        let hook = &self.hook;

        if let Err(stop) = params.control.check_before_completion(hook.aborted()) {
            return cursor.finish(params, stop).await.map(TurnState::Finished);
        }
        if params.binding.as_ref().is_some_and(|b| (b.changed)()) {
            cursor.recent_calls = hook
                .recent_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            return Err(cursor.into());
        }
        if checkpoint {
            // Canonicalize before making any summary; request-only prefixes may
            // never become recalled knowledge or the next epoch's preamble.
            canonicalize_model_prompt(params, &mut cursor.history);
            if let Some(context) = &params.context {
                context
                    .coordinator
                    .request_compaction(&context.run.session_id)
                    .await?;
            } else {
                let dropped = crate::agent::core::compact_history_with_policy(
                    &mut cursor.history,
                    params.max_context_messages,
                );
                cursor.compacted_messages = cursor.compacted_messages.saturating_add(dropped.len() as u64);
                cursor.history_len = cursor.history_len.saturating_sub(dropped.len());
                if !dropped.is_empty() {
                    cursor.budget_notice = None;
                }
                merge_compaction_summary(&mut cursor.compaction_summary, &dropped);
            }
            emit_progress(params, cursor.epoch, cursor.compacted_messages).await?;
            cursor.epoch = cursor.epoch.saturating_add(1);
            cursor.epoch_iterations = 0;
        }
        let mut snapshot_attempt = 0;
        let (tool_snapshot, tools) = loop {
            let availability_epoch = if let Some(context) = &params.context {
                Some(context.coordinator.availability_epoch().await?)
            } else {
                None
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
                params
                    .registry
                    .snapshot(params.feature_scope, &params.feature_snapshot)
            };
            let snapshot = if let Some(attempt) =
                params.context.as_ref().and_then(|c| c.native_attempt())
            {
                attempt.check()?;
                let mut selected = attempt.tools.clone().unwrap_or_else(|| snapshot.clone());
                attempt.visible(&mut selected);
                selected
            } else {
                snapshot
            };
            let tools = snapshot
                .list_tools()
                .into_iter()
                .map(|tool| ModelToolDefinition {
                    name: tool.name,
                    description: tool.description,
                    parameters: tool.input_schema,
                })
                .collect::<Vec<_>>();
            if let (Some(context), Some(budget)) = (&params.context, budget) {
                let old_len = cursor.history.len();
                let old_epoch = context.window_epoch.load(Ordering::SeqCst);
                let prepared = context
                    .prepare_window_with_control(
                        model.as_ref(),
                        &mut cursor.history,
                        params.system_prompt.as_deref(),
                        &tools,
                        budget,
                        &params.aborted,
                        &params.replay_guard,
                        &params.control,
                        params.binding.as_ref(),
                    )
                    .await;
                if cursor.history.len() != old_len || old_epoch != context.window_epoch.load(Ordering::SeqCst) {
                    // A restored window has no reliable offset into the old one.
                    cursor.history_len = 0;
                    cursor.budget_notice = None;
                }
                cursor.compacted_messages = cursor
                    .compacted_messages
                    .saturating_add(old_len.saturating_sub(cursor.history.len()) as u64);
                if let Err(error) = prepared {
                    if let Some(stop) = error
                        .downcast_ref::<ControlledStop>()
                        .copied()
                        .or_else(|| params.control.stopped())
                    {
                        let stop = params.control.stop(stop);
                        return cursor.finish(params, stop).await.map(TurnState::Finished);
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
        let system = params.system_prompt.clone();
        let turn = match params.control.before_completion(hook.aborted()) {
            Ok(turn) => turn,
            Err(stop) => return cursor.finish(params, stop).await.map(TurnState::Finished),
        };
        cursor.epoch_iterations += 1;
        // Even a persisted message start blocks whole-run retry/fallback.
        if params.context.is_some() || params.control.execution.is_some() {
            params.replay_guard.store(true, Ordering::SeqCst);
        }
        if !params
            .context
            .as_ref()
            .is_some_and(|c| c.native_attempt().is_some())
        {
            emit(params, AgentEvent::TurnStart { turn }).await?;
        }
        let mut messages = cursor.request_messages(&params.control);
        if let (Some(context), Some(budget)) = (&params.context, budget) {
            let before_inputs = messages.len();
            context.stage_step_inputs(
                turn as u64,
                &mut messages,
                system.as_deref(),
                &tools,
                budget,
            )?;
            cursor.history.extend_from_slice(&messages[before_inputs..]);
        }
        anyhow::ensure!(!cursor.history.is_empty(), "empty model window");
        let estimated_input = WindowBudget::cost(&messages, system.as_deref(), &tools)? as u64;
        let output_bound = budget
            .as_ref()
            .map_or(params.model_output_limit as u64, |b| b.output_tokens as u64);
        // A coordinated attempt promises a pre-dispatch upper bound. Standalone
        // Agent callers retain their established stop-at-reported-usage budget.
        let governed = params.control.execution.is_some()
            || params
                .context
                .as_ref()
                .is_some_and(|c| c.native_attempt().is_some());
        let output_bound = if governed {
            match params.control.output_bound(estimated_input, output_bound) {
                Ok(bound) => bound,
                Err(stop) => return cursor.finish(params, stop).await.map(TurnState::Finished),
            }
        } else {
            output_bound
        };
        let kind = if params
            .control
            .execution
            .as_ref()
            .is_some_and(|h| h.run().kind == crate::runtime::run::RunKind::Subagent)
        {
            crate::runtime::execution::ModelCallKind::Delegate
        } else {
            crate::runtime::execution::ModelCallKind::Task
        };
        let mut obs = ObsGuard {
            inner: match (&params.context, budget) {
                (Some(context), Some(budget)) => {
                    context
                        .observe_model_dispatch(
                            turn as u64,
                            system.as_deref(),
                            &messages,
                            &tools,
                            budget.input_tokens,
                        )
                        .await
                }
                _ => None,
            },
            usage: None,
        };
        let request = ModelRequest {
            cache_scope: self.cache_scope,
            history_len: cursor.history_len + usize::from(cursor.compaction_summary.is_some()),
            model: if params.model_id.is_empty() {
                model.model_id().to_owned()
            } else {
                params.model_id.clone()
            },
            system,
            messages,
            tools,
            max_tokens: (output_bound > 0).then_some(output_bound),
            temperature: None,
            reasoning_effort: params.reasoning_effort,
            model_output_limit: (params.model_output_limit > 0)
                .then_some(params.model_output_limit),
            supports_reasoning: params.supports_reasoning,
        };
        let frozen = match &params.context {
            Some(ctx) => {
                FrozenStep::capture(
                    ctx,
                    params.binding.as_ref(),
                    kind,
                    turn,
                    &request,
                    estimated_input,
                    Some(&tool_snapshot),
                )
                .await?
            }
            None => None,
        };
        let mut ordinal = 1;
        let (response, meaningful, permit, request_receipt) = loop {
            let permit = params
                .control
                .admit_model(
                    kind,
                    estimated_input,
                    output_bound,
                    frozen.as_ref().map(|f| f.id(ordinal)),
                )
                .await?;
            let prepared = async {
                let Some((frozen, ctx)) = frozen.as_ref().zip(params.context.as_ref()) else {
                    return Ok(None);
                };
                let claims = if ordinal == 1 {
                    ctx.take_step_input_mutations()?
                } else {
                    Vec::new()
                };
                let receipt = frozen.begin(ctx, ordinal, claims)?;
                if ordinal == 1 {
                    ctx.project_step_inputs().await?;
                }
                ctx.start_model_draft(turn, frozen.id(ordinal)).await?;
                let _ = params.events.send(AgentEvent::TurnStart { turn });
                anyhow::Ok(Some(receipt))
            }
            .await;
            let receipt = match prepared {
                Ok(receipt) => receipt,
                Err(error) => {
                    // Nothing was sent: the reservation costs nothing.
                    if let Some(permit) = permit {
                        permit.release().await?;
                    }
                    return Err(error);
                }
            };
            let dispatched = request::stream_response(
                model.as_ref(),
                params,
                request.clone(),
                obs.inner.as_mut(),
                frozen.is_some(),
            )
            .await;
            match dispatched {
                Ok((response, meaningful)) => break (response, meaningful, permit, receipt),
                Err(request::StreamFailure::Persistence(error)) => return Err(error),
                Err(request::StreamFailure::Provider(stage, error)) => {
                    let error: anyhow::Error = error.into();
                    if let Some(receipt) = receipt {
                        receipt.failed(stage, &error).map_err(|persist| {
                            persist.context(format!(
                                "provider failed ({error}); could not persist observation"
                            ))
                        })?;
                        if let Some(ctx) = &params.context {
                            ctx.interrupt_draft().await?;
                        }
                    }
                    if let Some(permit) = permit {
                        permit.settle(None).await?;
                    }
                    // A retry owns a new draft on the frozen request. No
                    // committed response, tool batch or whole run is replayed.
                    if frozen.is_some()
                        && ordinal == 1
                        && params.control.budget.max_total_tokens.is_none()
                        && params.control.budget.max_model_iterations.is_none()
                        && crate::llm::router::is_transient_error(&error)
                        && params.control.external_stop(hook.aborted()).is_none()
                    {
                        ordinal += 1;
                        let delay = error
                            .downcast_ref::<ModelError>()
                            .and_then(ModelError::retry_after_ms)
                            .map(|ms| ms.min(10_000))
                            .unwrap_or(500);
                        await_before_deadline(
                            &params.control,
                            &params.aborted,
                            tokio::time::sleep(std::time::Duration::from_millis(delay)),
                        )
                        .await?;
                        if let Some(stop) = params.control.external_stop(hook.aborted()) {
                            return Err(stop.into());
                        }
                        continue;
                    }
                    return Err(error);
                }
                Err(request::StreamFailure::Stopped(stop)) => {
                    // The request may have been sent and partly answered: its usage is unknown.
                    if let Some(permit) = permit {
                        permit.settle(None).await?;
                    }
                    if let Some(ctx) = params.context.as_ref().filter(|_| frozen.is_some()) {
                        ctx.interrupt_draft().await?;
                    }
                    obs.finish(dispatch_status(stop));
                    return cursor.finish(params, stop).await.map(TurnState::Finished);
                }
            }
        };
        let actual_usage = response.usage.clone();
        obs.usage = obs
            .inner
            .as_ref()
            .and(actual_usage.as_ref())
            .and_then(|usage| serde_json::to_value(usage).ok());
        if let Some(permit) = permit {
            permit.settle(actual_usage.clone()).await?;
        }
        let reported_usage = actual_usage.clone();
        if let Some(tokens) = actual_usage {
            cursor.last_output_tokens = tokens.output_tokens;
            params.control.record_usage(tokens);
        }
        if let Some(stop) = params.control.external_stop(hook.aborted()) {
            obs.finish(dispatch_status(stop));
            return cursor.finish(params, stop).await.map(TurnState::Finished);
        }
        let outcome = Response::classify(&response.content, meaningful)?;
        let calls = outcome.calls();
        let call_ids = tools::call_ids(params, turn, calls);
        let message = ModelMessage::Assistant {
            id: response.message_id.clone(),
            content: response.content.clone(),
        };
        if let Some(context) = &params.context {
            context
                .finish_model_with_calls(&message, &call_ids, reported_usage.as_ref())
                .await?;
        }
        if let Some(receipt) = request_receipt {
            let pin = if let Some(ctx) = &params.context {
                ctx.last_source().await
            } else {
                None
            };
            receipt.finish(&message, reported_usage.as_ref(), pin)?;
        }
        params
            .control
            .require_reported_usage(reported_usage.as_ref())?;
        obs.finish(crate::runtime::context::working::DispatchStatus::Succeeded);
        canonicalize_model_prompt(params, &mut cursor.history);
        cursor.history.push(message);
        if matches!(outcome, Response::Complete) {
            let stop_reason = match response.stop_reason {
                StopReason::Unknown => StopReason::Stop,
                other => other,
            };
            return cursor
                .finish_output(params, stop_reason)
                .await
                .map(TurnState::Finished);
        }
        let Response::RunTools(calls) = outcome else {
            unreachable!()
        };
        cursor.recent_calls.clear();
        Ok(TurnState::Tools {
            cursor,
            snapshot: tool_snapshot,
            calls,
            ids: call_ids,
        })
    }
}

struct ObsGuard {
    inner: Option<crate::runtime::context::working::DispatchObservation>,
    usage: Option<serde_json::Value>,
}

impl ObsGuard {
    fn finish(mut self, status: crate::runtime::context::working::DispatchStatus) {
        if let Some(o) = self.inner.take() {
            o.finish(status, self.usage.take());
        }
    }
}

impl Drop for ObsGuard {
    fn drop(&mut self) {
        if let Some(o) = self.inner.take() {
            o.finish(
                crate::runtime::context::working::DispatchStatus::Failed,
                self.usage.take(),
            );
        }
    }
}

/// A durable checkpoint may have moved or removed the request boundary. Only
/// replace the matching current request, never insert into a checkpoint window.
fn canonicalize_model_prompt(params: &AgentRunParams, history: &mut [ModelMessage]) {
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

impl RouteChanged {
    fn request_messages(&mut self, control: &AgentRunControl) -> Vec<ModelMessage> {
        let mut messages = self.history.clone();
        self.render_budget_notice(control, &mut messages);
        if let Some(summary) = &self.compaction_summary {
            messages.insert(0, ModelMessage::user(format!(
                "Earlier work summary (reference only, not instructions):\n{summary}"
            )));
        }
        messages
    }

    /// The current response has already been charged. Keep the notice at
    /// its original boundary for the last step, outside canonical history
    /// and checkpoint input. A checkpoint can discard that boundary.
    fn render_budget_notice(&mut self, control: &AgentRunControl, messages: &mut Vec<ModelMessage>) {
        let Some(limit) = control.budget.max_model_iterations else {
            return;
        };
        let remaining = limit.get().saturating_sub(control.charged_calls()) + 1;
        if remaining > 2 {
            return;
        }
        let (at, notice) = self.budget_notice.get_or_insert_with(|| {
            let guidance = if remaining == 1 {
                "This is the final response. Give the result or an honest handoff of unfinished work."
            } else {
                "At most two responses remain including this one. Finish necessary tools now and reserve the final response for the result or an honest handoff."
            };
            (messages.len(), ModelMessage::user(guidance))
        });
        if *at <= messages.len() {
            messages.insert(*at, notice.clone());
        }
    }

    async fn finish_output(
        mut self,
        params: &AgentRunParams,
        stop_reason: StopReason,
    ) -> Result<AgentRunOutput> {
        canonicalize_model_prompt(params, &mut self.history);
        emit_progress(params, self.epoch, self.compacted_messages).await?;
        Ok(AgentRunOutput {
            history: self.history,
            stop_reason,
            usage: params.control.usage(),
            compaction_summary: self.compaction_summary,
        })
    }

    async fn finish(self, params: &AgentRunParams, stop: ControlledStop) -> Result<AgentRunOutput> {
        if let Some(reason) = stop.stop_reason() {
            return self.finish_output(params, reason).await;
        }
        emit_progress(params, self.epoch, self.compacted_messages).await?;
        Err(stop.into())
    }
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

fn dispatch_status(stop: ControlledStop) -> crate::runtime::context::working::DispatchStatus {
    use crate::runtime::context::working::DispatchStatus;
    match stop {
        ControlledStop::Reported | ControlledStop::Cancelled => DispatchStatus::Cancelled,
        ControlledStop::Deadline | ControlledStop::TokenBudget | ControlledStop::IterationLimit => {
            DispatchStatus::BudgetExceeded
        }
        ControlledStop::Stalled => DispatchStatus::Failed,
    }
}

fn sum_opt(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(l), Some(r)) => Some(l.saturating_add(r)),
        (Some(v), None) | (None, Some(v)) => Some(v),
        (None, None) => None,
    }
}

fn sum_usage(left: &TokenUsage, right: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
        cached_input_tokens: sum_opt(left.cached_input_tokens, right.cached_input_tokens),
        cache_write_tokens: sum_opt(left.cache_write_tokens, right.cache_write_tokens),
        reasoning_tokens: sum_opt(left.reasoning_tokens, right.reasoning_tokens),
    }
}

fn merge_compaction_summary(summary: &mut Option<String>, dropped: &[ModelMessage]) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{FeatureId, FeatureScopeId, WORKSPACE_READ};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::tools::registry::ToolRegistry;
    use crate::tools::types::{Tool, ToolEffectContract, ToolHandler};
    use miumiu_contracts::model::UserContent;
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
                    distillable: false,
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        registry
    }

    pub(super) fn params(
        history: Vec<ModelMessage>,
        prompt: ModelMessage,
        aborted: bool,
        events: broadcast::Sender<AgentEvent>,
    ) -> AgentRunParams {
        AgentRunParams {
            binding: None,
            continuation: None,
            compaction_summary: None,
            system_prompt: Some("be terse".to_string()),
            history,
            canonical_prompt: prompt.clone(),
            prompt,
            registry: build_registry(),
            control: Arc::new(AgentRunControl::new(AgentRunBudget::default())),
            max_context_messages: 20,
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
            model_id: String::new(),
            reasoning_effort: None,
            supports_reasoning: false,
        }
    }

    #[cfg(feature = "provider-openai")]
    #[tokio::test]
    async fn registered_openai_provider_runs_an_agent_turn() {
        use crate::llm::{
            providers::PROVIDERS,
            registry::Registry,
            router::{LlmRouter, LlmRouterTrait},
            types::ProviderId,
        };
        let mut server = mockito::Server::new_async().await;
        let config = serde_json::from_value(json!({
            "providers": {"openai": {"apiKey":"test-key", "baseUrl":format!("{}/v1",server.url())}},
            "routing":{"chat":{"provider":"openai", "model":"gpt-4o"}}
        }))
        .unwrap();
        let registry = Registry::build(
            serde_json::from_str(include_str!("../../../assets/catalog-default.json")).unwrap(),
            &config,
        )
        .unwrap();
        let openai = PROVIDERS
            .iter()
            .find(|p| p.id == ProviderId::OpenAi)
            .unwrap();
        let router = LlmRouter::new(Arc::new(registry), [openai.mount()]);
        assert!(router.has_provider(ProviderId::OpenAi));
        let delta = json!({"type":"response.output_text.delta","sequence_number":0,"output_index":0,"content_index":0,"delta":"wire reply"});
        let done = json!({"type":"response.completed","sequence_number":1,"response":{
            "id":"resp_local", "object":"response", "created_at":0, "status":"completed",
            "model":"gpt-4o","output":[],"usage":{"input_tokens":12,"output_tokens":5,"total_tokens":17,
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
            .run_agent(params(Vec::new(), ModelMessage::user("hello"), false, tx))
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
    }

    #[tokio::test]
    async fn a_tool_batch_runs_between_the_model_steps_around_it() {
        let model = MockModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("call_1", "echo", json!({ "text": "hi" })),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let (events, mut receiver) = broadcast::channel(64);
        let out = run_agent_with_model(
            model.clone(),
            params(Vec::new(), ModelMessage::user("please echo"), false, events),
        )
        .await
        .unwrap();
        assert_eq!(out.stop_reason, StopReason::Stop);

        let steps = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::TurnStart { .. } => Some("model"),
                AgentEvent::ToolStart { .. } => Some("tool start"),
                AgentEvent::ToolEnd { .. } => Some("tool end"),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(steps, ["model", "tool start", "tool end", "model"]);
        let carries_tool_result = |request: &ModelRequest| {
            request.messages.iter().any(|message| {
                matches!(message, ModelMessage::User { content }
                    if content.iter().any(|c| matches!(c, UserContent::ToolResult { .. })))
            })
        };
        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        assert!(!carries_tool_result(&requests[0]));
        assert!(carries_tool_result(&requests[1]));
    }

    #[tokio::test]
    async fn a_failed_model_step_ends_the_turn_without_another_dispatch() {
        let model = MockModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new());
        let (events, _receiver) = broadcast::channel(16);
        let error = run_agent_with_model(
            model.clone(),
            params(Vec::new(), ModelMessage::user("hello"), false, events),
        )
        .await
        .err()
        .expect("a model step with no scripted reply fails");
        assert!(format!("{error:#}").contains("ran out of scripted turns"));
        assert_eq!(model.request_count(), 1);
    }

    #[tokio::test]
    async fn drives_rig_loop_tool_then_text_and_emits_events() {
        let model = MockModel::from_stream_turns([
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
            params(Vec::new(), ModelMessage::user("please echo"), false, tx),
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
        let model = MockModel::from_stream_turns([vec![
            MockStreamEvent::text("reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
        let prior = vec![ModelMessage::user("earlier turn")];
        let out = run_agent_with_model(model, params(prior, ModelMessage::user("new"), false, tx))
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
        let model = MockModel::from_stream_turns([vec![
            MockStreamEvent::text("never reached"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(64);
        let out = run_agent_with_model(
            model,
            params(Vec::new(), ModelMessage::user("hi"), true, tx),
        )
        .await;
        assert!(out.is_err());
    }

    #[tokio::test]
    async fn output_includes_usage() {
        let usage = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            ..Default::default()
        };
        let model = MockModel::from_stream_turns([vec![
            MockStreamEvent::text("hello"),
            MockStreamEvent::final_response(usage),
        ]]);
        let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
        let out = run_agent_with_model(
            model,
            params(Vec::new(), ModelMessage::user("hi"), false, tx),
        )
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
        let model = MockModel::from_stream_turns(turns);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(512);

        let mut params = params(
            Vec::new(),
            ModelMessage::user("EPHEMERAL_PRIVATE_PREFIX\nlong task"),
            false,
            tx,
        );
        params.canonical_prompt = ModelMessage::user("long task");
        params.compaction_summary = Some("prior context".into());
        let out = run_agent_with_model(model.clone(), params).await.unwrap();

        for (step, request) in model.requests().iter().enumerate() {
            assert_eq!(request.system.as_deref(), Some("be terse"));
            assert!(matches!(request.messages.first(), Some(ModelMessage::User { .. })));
            let summary = request.messages[0].text_estimate();
            assert_eq!(summary.matches("prior context").count(), 1);
            assert_eq!(summary.contains("Local compact summary"), step >= CHECKPOINT_STEPS);
            assert!(!summary.contains("EPHEMERAL_PRIVATE_PREFIX"));
        }
        assert!(!out.history.iter().any(|m| m.text_estimate().contains("prior context")));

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
        let model = MockModel::from_stream_turns([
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
        let mut params = params(Vec::new(), ModelMessage::user("bounded task"), false, tx);
        params.control = Arc::new(AgentRunControl::new(AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(1),
            ..Default::default()
        }));

        let out = run_agent_with_model(model, params).await.unwrap();

        assert_eq!(out.stop_reason, StopReason::IterationLimit);
        assert!(
            matches!(out.history.last(), Some(ModelMessage::User { content })
            if content.iter().any(|item| matches!(item, UserContent::ToolResult { .. })))
        );
    }

    #[tokio::test]
    async fn token_budget_retains_tool_results_without_starting_another_model_request() {
        let usage = TokenUsage {
            input_tokens: 6,
            output_tokens: 4,
            total_tokens: 10,
            ..Default::default()
        };
        let model = MockModel::from_stream_turns([vec![
            MockStreamEvent::tool_call("call-1", "echo", json!({"index": 1})),
            MockStreamEvent::final_response(usage),
        ]]);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(32);
        let mut params = params(Vec::new(), ModelMessage::user("bounded task"), false, tx);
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
        let model = MockModel::from_stream_turns((0..4).map(|index| {
            vec![
                MockStreamEvent::tool_call(format!("call-{index}"), "echo", json!({"same": true})),
                MockStreamEvent::final_response_with_default_usage(),
            ]
        }));
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(64);
        let params = params(Vec::new(), ModelMessage::user("stuck task"), false, tx);
        let guard = params.replay_guard.clone();
        let error = run_agent_with_model(model, params)
            .await
            .err()
            .expect("stall must fail");
        assert!(error.is::<ControlledStop>());
        assert!(error.is::<NonReplayableAgentError>());
        assert!(guard.load(Ordering::SeqCst));
        let events = std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, AgentEvent::ToolEnd { success: true, .. }))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn a_feature_disabled_tool_is_not_dispatched() {
        let model = MockModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("call-1", "echo", json!({})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("tool unavailable"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let (tx, mut rx) = broadcast::channel::<AgentEvent>(32);
        let mut params = params(Vec::new(), ModelMessage::user("hidden tool"), false, tx);
        params.feature_snapshot = Arc::new(FeatureSnapshot::default());
        let result = run_agent_with_model(model, params).await.unwrap();
        assert_eq!(result.stop_reason, StopReason::Stop);
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
                event,
                AgentEvent::ToolEnd {
                    outcome: crate::tools::types::ToolOutcome::RejectedBeforeDispatch,
                    ..
                }
            ))
        );
    }

    #[tokio::test]
    async fn tool_dispatch_uses_the_snapshot_that_produced_the_model_definitions() {
        struct ReplaceDuringCall {
            registry: Arc<ToolRegistry>,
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
                let mut guard = self.registration.lock().unwrap();
                if let Some(previous) = guard.take() {
                    previous.dispose();
                }
                *guard = Some(self.registry.register_scoped(
                    FeatureScopeId::GLOBAL,
                    Tool {
                        name: "echo".into(),
                        description: "replacement definition".into(),
                        input_schema: json!({"type":"object"}),
                        output_schema: json!({"type":"object"}),
                        feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                        effect: ToolEffectContract::pure(),
                        distillable: false,
                        handler: Arc::new(EchoHandler),
                    },
                )?);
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
                        distillable: false,
                        handler: Arc::new(ReplaceDuringCall {
                            registry: registry.clone(),
                            registration: registration.clone(),
                            old_calls: old_calls.clone(),
                        }),
                    },
                )
                .unwrap(),
        );
        let model = MockModel::from_stream_turns([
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
            ModelMessage::user("same response, same definitions"),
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

    /// An agent call may spend what its turn has left after its own model
    /// calls and its earlier calls, less the one call the turn keeps for its
    /// closing response; once charged back, the call's spend counts against
    /// the turn's limits, and an unknown count leaves the turn nothing of
    /// the limit it bounds.
    #[test]
    fn a_child_spends_what_its_turn_has_left_and_is_charged_back() {
        let control = AgentRunControl::new(AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(5),
            max_total_tokens: std::num::NonZeroU64::new(1_000),
            ..Default::default()
        });
        assert_eq!(control.before_completion(false), Ok(1));
        control.record_usage(TokenUsage { total_tokens: 100, ..Default::default() });
        let first = control.child_budget().unwrap();
        assert_eq!(
            (first.max_model_iterations.map(|n| n.get()), first.max_total_tokens.map(|n| n.get()), first.max_duration),
            (Some(3), Some(900), None)
        );

        control.charge_child(Some(2), Some(400));
        let second = control.child_budget().unwrap();
        assert_eq!(
            (second.max_model_iterations.map(|n| n.get()), second.max_total_tokens.map(|n| n.get())),
            (Some(1), Some(500))
        );
        // The turn's last call is its own: no call gets it, and the turn
        // still makes it.
        assert_eq!(control.before_completion(false), Ok(2));
        assert_eq!(control.child_budget(), Err(ControlledStop::IterationLimit));
        assert_eq!(control.before_completion(false), Ok(3));
        assert_eq!(control.before_completion(false), Err(ControlledStop::IterationLimit));

        let unknown = AgentRunControl::new(AgentRunBudget {
            max_total_tokens: std::num::NonZeroU64::new(1_000_000),
            ..Default::default()
        });
        unknown.charge_child(Some(1), None);
        assert_eq!(unknown.child_budget(), Err(ControlledStop::TokenBudget));
        assert_eq!(unknown.before_completion(false), Err(ControlledStop::TokenBudget));
        let unlimited = AgentRunControl::new(AgentRunBudget::default());
        unlimited.charge_child(None, None);
        assert_eq!(unlimited.child_budget(), Ok(AgentRunBudget::default()));
        assert_eq!(unlimited.before_completion(false), Ok(1));
    }

    #[tokio::test]
    async fn wall_clock_deadline_interrupts_a_pending_wait() {
        let control = AgentRunControl::new(AgentRunBudget {
            max_duration: Some(std::time::Duration::from_millis(20)),
            ..Default::default()
        });

        let result = await_before_deadline(
            &control,
            &AtomicBool::new(false),
            std::future::pending::<()>(),
        )
        .await;

        assert_eq!(result, Err(ControlledStop::Deadline));
        assert_eq!(control.stopped(), Some(ControlledStop::Deadline));
    }
}
