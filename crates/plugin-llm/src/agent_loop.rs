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

use miumiu_contracts::features::{FeatureScopeId, FeatureSnapshot};
use miumiu_contracts::llm::{
    AgentEvent, AgentRunBudget, CacheStatus, ModelUsage, StopReason, TokenUsage, UsageSource,
};
use miumiu_contracts::prompts::SegmentDigestView;
use miumiu_core::RunContext;
use miumiu_storage_contracts::{IterationStatus, PrefixStability, ShadowIterationRecord};
use plugin_context::{bounded_tool_output, ContextTurn, WindowBudget};
use plugin_prompts::{PromptSegment, SegmentBoundary, SegmentKind};
use plugin_tools::rig_bridge::MiumiuTool;
use plugin_tools::ToolRegistry;

/// A finite implementation epoch bounds the working window, not task completion.
/// Reaching it checkpoints history and immediately resumes the same run.
const RIG_EPOCH_MAX_TURNS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ControlledStop {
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
            Self::IterationLimit => Some(StopReason::IterationLimit),
            Self::TokenBudget => Some(StopReason::TokenBudget),
            Self::Deadline => Some(StopReason::Deadline),
            Self::Cancelled | Self::Stalled => None,
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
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

pub struct AgentRunControl {
    budget: AgentRunBudget,
    started_at: tokio::time::Instant,
    model_iterations: AtomicUsize,
    /// Accumulated usage across the run. `None` means "no usage observed yet":
    /// the first observation seeds the accumulator verbatim so an optional
    /// cache/reasoning detail is never `zip()`-ed out by an all-`None` initial
    /// state. Subsequent observations fold onto the current body.
    usage: Mutex<Option<TokenUsage>>,
    /// Per-iteration rich usage records (one per model dispatch). Carries the
    /// cache status so a provider that never reports cache usage stays
    /// distinguishable from a genuine miss.
    model_usage: Mutex<Vec<ModelUsage>>,
    /// Stable-prefix digest (system + tool schemas) of the PREVIOUS production
    /// dispatch this run performed, used for consecutive-production prefix
    /// stability. `None` until the first dispatch.
    last_production_prefix: Mutex<Option<[u8; 32]>>,
    stop: Mutex<Option<ControlledStop>>,
}

/// Aggregated cache-hit/miss/not-reported counts across a whole run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStatusSummary {
    pub hit_count: u64,
    pub miss_count: u64,
    pub not_reported_count: u64,
}

impl CacheStatusSummary {
    /// Total observations folded into this summary.
    pub fn total(&self) -> u64 {
        self.hit_count
            .saturating_add(self.miss_count)
            .saturating_add(self.not_reported_count)
    }
}

impl AgentRunControl {
    pub fn new(budget: AgentRunBudget) -> Self {
        Self {
            budget,
            started_at: tokio::time::Instant::now(),
            model_iterations: AtomicUsize::new(0),
            usage: Mutex::new(None),
            model_usage: Mutex::new(Vec::new()),
            last_production_prefix: Mutex::new(None),
            stop: Mutex::new(None),
        }
    }

    /// Check a model boundary without consuming an iteration. Checkpoint
    /// generation uses the same policy as ordinary task completions.
    pub(crate) fn check_before_completion(
        &self,
        aborted: bool,
    ) -> std::result::Result<(), ControlledStop> {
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
        match &mut *total {
            // First observation seeds the accumulator verbatim: optional
            // cache/reasoning detail must survive instead of being zipped with
            // an all-`None` default.
            existing @ None => *existing = Some(usage),
            Some(existing_usage) => *existing_usage = sum_usage(existing_usage, &usage),
        }
    }

    pub(crate) fn usage(&self) -> TokenUsage {
        self.usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .unwrap_or_default()
    }

    /// Record one model dispatch's rich usage (with cache status).
    pub(crate) fn record_model_usage(&self, usage: ModelUsage) {
        self.model_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(usage);
    }

    /// Snapshot every recorded per-iteration rich usage record, in order.
    pub(crate) fn model_usages(&self) -> Vec<ModelUsage> {
        self.model_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Record this dispatch's production stable-prefix digest and return the
    /// consecutive-production stability versus the PREVIOUS production dispatch
    /// in the same run. The first dispatch has no prior sample and is reported
    /// as [`PrefixStability::Unavailable`] (never fabricated as `Stable`).
    pub(crate) fn note_production_prefix(&self, digest: [u8; 32]) -> PrefixStability {
        let mut lock = self
            .last_production_prefix
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let stability = match *lock {
            Some(previous) if previous == digest => PrefixStability::Stable,
            Some(_) => PrefixStability::Changed,
            None => PrefixStability::Unavailable,
        };
        *lock = Some(digest);
        stability
    }

    /// Fold all recorded per-iteration cache statuses into a hit/miss/not-
    /// reported summary. A record with no reported cache status (legacy rig
    /// fallback) counts as `NotReported`.
    pub(crate) fn cache_status_summary(&self) -> CacheStatusSummary {
        let lock = self
            .model_usage
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut summary = CacheStatusSummary::default();
        for record in lock.iter() {
            match record.cache_status {
                Some(CacheStatus::Hit) => summary.hit_count += 1,
                Some(CacheStatus::Miss) => summary.miss_count += 1,
                Some(CacheStatus::NotReported) | None => summary.not_reported_count += 1,
            }
        }
        summary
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
    let Some(deadline) = control.deadline() else {
        return Ok(future.await);
    };
    tokio::time::timeout_at(deadline, future)
        .await
        .map_err(|_| control.stop(ControlledStop::Deadline))
}

// Bridge: the bounded working-window flow in plugin-context drives a checkpoint
// model call through this object-safe lease so it never names the root agent
// loop. ControlledStop maps to anyhow for the plugin-context side.
#[async_trait::async_trait]
impl miumiu_storage_contracts::WindowRunControl for AgentRunControl {
    fn before_completion(&self, aborted: bool) -> anyhow::Result<usize> {
        self.before_completion(aborted)
            .map_err(|stop| anyhow::anyhow!(stop.to_string()))
    }

    fn external_stop(&self, aborted: bool) -> Option<anyhow::Error> {
        self.external_stop(aborted)
            .map(|stop| anyhow::anyhow!(stop.to_string()))
    }

    fn record_usage(&self, usage: TokenUsage) {
        AgentRunControl::record_usage(self, usage)
    }

    async fn await_deadline<F>(&self, future: F) -> anyhow::Result<F::Output>
    where
        F: std::future::Future + Send,
    {
        await_before_deadline(self, future)
            .await
            .map_err(|stop| anyhow::anyhow!(stop.to_string()))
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

/// Side-channel sink that receives one shadow-planner iteration record per model
/// dispatch. The loop NEVER modifies the production request based on this; the
/// record carries only metadata (digests, token counts, enum values).
///
/// `observe_metric` forwards low-cardinality metric observations; the default
/// implementation is a no-op so hosts that only persist iteration records do not
/// need to route metrics.
pub trait ShadowIterationSink: Send + Sync {
    /// Persist one shadow iteration metadata record. Returns an error if the
    /// durable store rejects the record; callers decide how to tolerate it
    /// (the production loop treats it as non-fatal but logs it loudly).
    fn record_iteration(&self, record: ShadowIterationRecord) -> anyhow::Result<()>;

    /// Forward a low-cardinality metric observation (name, value, labels).
    /// Labels are guaranteed to be section/enum tokens only — never prompt
    /// bodies or high-cardinality ids.
    fn observe_metric(&self, _name: &str, _value: f64, _labels: &[(String, String)]) {}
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
    pub control: Arc<AgentRunControl>,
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
    /// When true, the shadow planner projects an experimental candidate from
    /// the working-context snapshot and compares it against the production
    /// manifest (added/removed/modified sections, token delta). It never
    /// modifies the production prompt or request; this flag only controls
    /// whether the optional candidate projection is computed. The base
    /// telemetry record (usage, digests, TTFT, latency, status) is always
    /// written when a sink is present.
    pub shadow_planner_enabled: bool,
    /// Side-channel sink for per-iteration shadow records. When present, every
    /// model dispatch produces a record (regardless of the shadow toggle);
    /// never influences the request.
    pub shadow_sink: Option<Arc<dyn ShadowIterationSink>>,
    /// Resolved model identifier (e.g. "gpt-4o", "claude-sonnet-4"). Supplied
    /// by the provider adapter from the real route resolution; never a test
    /// constant.
    pub model_id: String,
    /// Resolved provider identifier (e.g. "openai", "anthropic"). Supplied by
    /// the provider adapter from the real route resolution.
    pub provider_id: String,
}

/// What the agent loop produced for one turn.
pub struct AgentRunOutput {
    /// Full accumulated conversation history (prior history + this turn's user,
    /// assistant, and tool messages), excluding the preamble. The caller stores
    /// this for the next turn's `with_history`.
    pub history: Vec<RigMessage>,
    pub stop_reason: StopReason,
    pub usage: TokenUsage,
    /// Per-iteration rich usage records (one per model dispatch), carrying the
    /// cache status. Empty when the loop never observed usage.
    pub model_usages: Vec<ModelUsage>,
    /// Folded cache hit/miss/not-reported counts across the run.
    pub cache_summary: CacheStatusSummary,
    pub compaction_summary: Option<String>,
    pub canonical_prompt_applied: bool,
}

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
    // Compacted-message watermark to compute the *per-iteration* compact delta.
    let mut recorded_compacted = 0_u64;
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
                        &*params.control,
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
        if params.context.is_some() {
            params.replay_guard.store(true, Ordering::SeqCst);
        }
        emit(&params, AgentEvent::TurnStart { turn }).await?;
        let prompt = history
            .last()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("empty model window"))?;
        // --- Shadow side-channel (read-only; never touches `request`) --------
        // Capture the REAL production request segments at request-prepare, then
        // finalize the record when this dispatch reaches a terminal state. The
        // record is produced whenever a sink is present — regardless of the
        // shadow toggle — because usage/metrics/TTFT/latency/status are base
        // telemetry. The toggle only gates the optional candidate projection
        // (shadow delta). Captured before `system` / `tools` are moved into the
        // request.
        let run_id = params
            .run_context
            .as_ref()
            .map(|run| run.run_id.clone())
            .unwrap_or_default();
        let shadow_guard_inner = params.shadow_sink.as_ref().map(|sink| GuardInner {
            sink: sink.clone(),
            pending: capture_pending_shadow(
                &params,
                turn as u32,
                system.as_deref(),
                &history,
                &tools,
            ),
            run_id: run_id.clone(),
            model_id: params.model_id.clone(),
            provider_id: params.provider_id.clone(),
        });
        // RAII guard guarantees a terminal record even on an unanticipated `?`
        // or when the whole future is dropped mid-flight (caller cancellation).
        let mut shadow_guard = PendingShadowGuard::new(shadow_guard_inner);
        let mut request = model
            .completion_request(prompt)
            .messages(history[..history.len() - 1].to_vec())
            .tools(tools);
        if let Some(system) = system {
            request = request.preamble(system);
        }
        if let Some(budget) = &budget {
            request = request.max_tokens(budget.output_tokens as u64);
        }
        // Prefix stability is now computed inside capture_pending_shadow based
        // on whether a working-context snapshot was available for the candidate
        // projection. Without a snapshot it is Unavailable (never fabricated
        // as Stable). We no longer do a production-to-production comparison
        // here because the shadow record's prefix_stable reflects the candidate
        // comparison, not consecutive production requests.
        let dispatch_started = tokio::time::Instant::now();
        let mut ttft_ms: Option<u64> = None;

        let mut stream = match await_before_deadline(&params.control, request.stream()).await {
            // request.stream() failed (HTTP non-2xx / connection refused / SSE
            // setup). Finalize as Error BEFORE propagating so this attempt still
            // gets a unique terminal record instead of being dropped by `?`.
            Ok(Err(error)) => {
                shadow_guard.finish(
                    None,
                    None,
                    compacted_messages,
                    &mut recorded_compacted,
                    IterationStatus::Error,
                );
                return Err(error.into());
            }
            Ok(Ok(stream)) => stream,
            Err(stop) => {
                shadow_guard.finish(
                    None,
                    None,
                    compacted_messages,
                    &mut recorded_compacted,
                    iteration_status_from_stop(&stop),
                );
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
                shadow_guard.finish(
                    None,
                    ttft_ms,
                    compacted_messages,
                    &mut recorded_compacted,
                    IterationStatus::Cancelled,
                );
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
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(stop) => {
                    shadow_guard.finish(
                        None,
                        ttft_ms,
                        compacted_messages,
                        &mut recorded_compacted,
                        iteration_status_from_stop(&stop),
                    );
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
            let item = match item {
                Ok(item) => item,
                Err(error) => {
                    shadow_guard.finish(
                        None,
                        ttft_ms,
                        compacted_messages,
                        &mut recorded_compacted,
                        IterationStatus::Error,
                    );
                    return Err(error.into());
                }
            };
            match item {
                StreamedAssistantContent::Text(text) => {
                    meaningful |= !text.text.is_empty();
                    // TTFT = time from request.stream() to the first non-empty
                    // text delta (not the first arbitrary SSE event).
                    if ttft_ms.is_none() && !text.text.is_empty() {
                        ttft_ms = Some(dispatch_started.elapsed().as_millis() as u64);
                    }
                    params.replay_guard.store(true, Ordering::SeqCst);
                    if let Err(error) =
                        emit(&params, AgentEvent::TextDelta { delta: text.text }).await
                    {
                        shadow_guard.finish(
                            None,
                            ttft_ms,
                            compacted_messages,
                            &mut recorded_compacted,
                            IterationStatus::Error,
                        );
                        return Err(error);
                    };
                }
                StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                    params.replay_guard.store(true, Ordering::SeqCst);
                    if let Err(error) =
                        emit(&params, AgentEvent::Reasoning { delta: reasoning }).await
                    {
                        shadow_guard.finish(
                            None,
                            ttft_ms,
                            compacted_messages,
                            &mut recorded_compacted,
                            IterationStatus::Error,
                        );
                        return Err(error);
                    };
                }
                StreamedAssistantContent::ToolCall { .. } => meaningful = true,
                StreamedAssistantContent::Reasoning(_)
                | StreamedAssistantContent::ToolCallDelta { .. }
                | StreamedAssistantContent::Final(_) => {}
            }
        }
        if let Some(stop) = params.control.external_stop(hook.aborted()) {
            shadow_guard.finish(
                None,
                ttft_ms,
                compacted_messages,
                &mut recorded_compacted,
                IterationStatus::Cancelled,
            );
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
            shadow_guard.finish(
                None,
                ttft_ms,
                compacted_messages,
                &mut recorded_compacted,
                IterationStatus::Error,
            );
            return Err(anyhow::anyhow!("model returned no text or tool calls"));
        }
        // Rich usage: serialize the provider's raw streaming response and
        // project only the whitelisted usage fields. This preserves the
        // NotReported vs Miss distinction (rig's typed `Usage` collapses the
        // two to 0). Falls back to rig's basic `GetTokenUsage` when the raw
        // object carries no usage at all.
        // Rich usage: project the provider's raw streaming response. This only
        // recognizes OpenAI-Responses-shaped usage objects; for any other wire
        // shape it returns `None` and we fall back to rig's typed extraction,
        // which reports `NotReported` rather than inventing a cache status.
        let this_model_usage: Option<ModelUsage> = match rich_usage_from_stream(
            stream.response.as_ref(),
            &params.model_id,
            &params.provider_id,
        ) {
            Some((rich, model_usage)) => {
                last_output_tokens = rich.output_tokens;
                params.control.record_usage(rich);
                params.control.record_model_usage(model_usage.clone());
                Some(model_usage)
            }
            None => match stream
                .response
                .as_ref()
                .and_then(GetTokenUsage::token_usage)
            {
                Some(tokens) => {
                    last_output_tokens = tokens.output_tokens;
                    params.control.record_usage(TokenUsage {
                        input_tokens: tokens.input_tokens,
                        output_tokens: tokens.output_tokens,
                        total_tokens: tokens.total_tokens,
                        ..Default::default()
                    });
                    let usage = TokenUsage {
                        input_tokens: tokens.input_tokens,
                        output_tokens: tokens.output_tokens,
                        total_tokens: tokens.total_tokens,
                        ..Default::default()
                    };
                    let model_usage = ModelUsage {
                        tokens: usage,
                        model_id: params.model_id.clone(),
                        provider_id: params.provider_id.clone(),
                        cache_status: Some(CacheStatus::NotReported),
                    };
                    params.control.record_model_usage(model_usage.clone());
                    Some(model_usage)
                }
                None => None,
            },
        };
        // Finalize this dispatch's shadow record exactly once, carrying its own
        // per-call usage / TTFT / latency / status. Also emits the per-call
        // cache-status metric (never a cumulative summary).
        shadow_guard.finish(
            this_model_usage,
            ttft_ms,
            compacted_messages,
            &mut recorded_compacted,
            IterationStatus::Success,
        );
        let message = RigMessage::Assistant {
            id: stream.message_id.clone(),
            content: stream.choice.clone(),
        };
        if let Some(context) = &params.context {
            context.finish_model(&message).await?;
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
                output = bounded_tool_output(&output, budget.tool_bytes(call_count));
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
        model_usages: params.control.model_usages(),
        cache_summary: params.control.cache_status_summary(),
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

fn sum_usage(left: &TokenUsage, right: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: left.input_tokens.saturating_add(right.input_tokens),
        output_tokens: left.output_tokens.saturating_add(right.output_tokens),
        total_tokens: left.total_tokens.saturating_add(right.total_tokens),
        // Cache / reasoning detail accumulates per turn only when both sides
        // report it. `None + Some(x)` stays `None` on purpose: a provider that
        // omitted the field cannot be summed with one that reported it, and we
        // must never turn `None` ("not reported") into `Some(0)` (a miss).
        cached_input_tokens: left
            .cached_input_tokens
            .zip(right.cached_input_tokens)
            .map(|(a, b)| a.saturating_add(b)),
        cache_write_tokens: left
            .cache_write_tokens
            .zip(right.cache_write_tokens)
            .map(|(a, b)| a.saturating_add(b)),
        reasoning_tokens: left
            .reasoning_tokens
            .zip(right.reasoning_tokens)
            .map(|(a, b)| a.saturating_add(b)),
        // Raw per-turn usage objects do not aggregate; drop when summing.
        provider_raw: None,
    }
}

/// Project the raw provider streaming response into rich [`TokenUsage`] +
/// [`ModelUsage`], preserving the NotReported/Miss/Hit distinction that rig's
/// typed `Usage` collapses (it flattens both "not reported" and "miss" to 0).
///
/// Returns `None` when the raw response carries no token usage at all (every
/// scalar is zero), so the caller can fall back to rig's [`GetTokenUsage`].
/// The cache status is derived from whether `cached_tokens` was present:
/// `None` => NotReported, `Some(0)` => Miss, `Some(n>0)` => Hit.
fn rich_usage_from_stream<R: Serialize>(
    response: Option<&R>,
    model_id: &str,
    provider_id: &str,
) -> Option<(TokenUsage, ModelUsage)> {
    let response = response?;
    let value = serde_json::to_value(response).ok()?;
    // The typed R is either the usage object itself or a wrapper carrying a
    // `usage` field (e.g. the Responses API streaming response). Prefer the
    // nested object, but tolerate a bare usage object too.
    let usage_obj = value.get("usage").unwrap_or(&value);
    if !usage_obj.is_object() {
        return None;
    }
    let tokens = TokenUsage::from_openai_responses_usage(usage_obj);
    // A fully-empty usage (no scalar counts) is treated as "no rich usage" so
    // the caller falls back to rig's typed extraction path.
    if tokens.total_tokens == 0 && tokens.input_tokens == 0 && tokens.output_tokens == 0 {
        return None;
    }
    let cache_status = match tokens.cached_input_tokens {
        None => CacheStatus::NotReported,
        Some(0) => CacheStatus::Miss,
        Some(_) => CacheStatus::Hit,
    };
    let model_usage = ModelUsage {
        tokens: tokens.clone(),
        model_id: model_id.to_string(),
        provider_id: provider_id.to_string(),
        cache_status: Some(cache_status),
    };
    Some((tokens, model_usage))
}

// ===========================================================================
// Shadow side-channel: request-prepare capture + terminal finalize.
//
// The record is built in two halves so it can carry the REAL production request
// shape (system / history / tool definitions) AND the per-dispatch usage, TTFT
// and latency that are only known once the stream ends. It never carries prompt
// bodies and never mutates the production request.
// ===========================================================================

/// Map a controlled-stop reason to a shadow terminal status.
fn iteration_status_from_stop(stop: &ControlledStop) -> IterationStatus {
    match stop {
        ControlledStop::Cancelled => IterationStatus::Cancelled,
        // Deadline / stall / budget mid-dispatch are failures, not user cancels.
        _ => IterationStatus::Error,
    }
}

/// Metadata captured at request-prepare, finalized when the dispatch ends.
struct PendingShadowIteration {
    iteration: u32,
    segment_digests: Vec<SegmentDigestView>,
    production_prefix_digest: [u8; 32],
    production_tokens: u64,
    /// Candidate token estimate. `None` when shadow is off or no snapshot.
    shadow_tokens: Option<u64>,
    /// `candidate - production`. `None` exactly when there is no candidate.
    token_delta: Option<i64>,
    /// Consecutive-production prefix stability (this vs previous production).
    prefix_stable: PrefixStability,
    /// Candidate-vs-production prefix stability.
    candidate_prefix: PrefixStability,
    memory_query_digest: Option<[u8; 32]>,
    memory_content_digest: Option<[u8; 32]>,
    wc_revision: u64,
    wc_watermark: String,
    started_at: tokio::time::Instant,
}

/// Digest-only view of the REAL production request segments. Kinds mirror the
/// wire layout the model actually sees: `system`, per-`role` history
/// (`user` / `assistant` / `tool`), and `tool_definitions`.
fn production_segment_digests(
    system: Option<&str>,
    history: &[RigMessage],
    tools: &[ToolDefinition],
) -> Vec<SegmentDigestView> {
    let mut segments = Vec::new();
    if let Some(system) = system {
        segments.push(SegmentDigestView {
            kind: "system".to_string(),
            digest: blake3::hash(system.as_bytes()).into(),
        });
    }
    for message in history {
        let kind = match message {
            RigMessage::User { content } => {
                if content
                    .iter()
                    .any(|part| matches!(part, UserContent::ToolResult(_)))
                {
                    "tool"
                } else {
                    "user"
                }
            }
            RigMessage::Assistant { .. } => "assistant",
            _ => "other",
        };
        let bytes = serde_json::to_vec(message).unwrap_or_default();
        segments.push(SegmentDigestView {
            kind: kind.to_string(),
            digest: blake3::hash(&bytes).into(),
        });
    }
    if !tools.is_empty() {
        if let Ok(bytes) = serde_json::to_vec(tools) {
            segments.push(SegmentDigestView {
                kind: "tool_definitions".to_string(),
                digest: blake3::hash(&bytes).into(),
            });
        }
    }
    segments
}

/// Extract concatenated text content from a rig message for token estimation.
/// Only text-bearing parts are included; tool results are summarized by their
/// serialized size.
fn rig_message_text(message: &RigMessage) -> String {
    match message {
        RigMessage::User { content } => {
            let mut out = String::new();
            for part in content.iter() {
                match part {
                    UserContent::Text(text) => out.push_str(&text.text),
                    UserContent::ToolResult(result) => {
                        if let Ok(bytes) = serde_json::to_vec(result) {
                            out.push_str(&String::from_utf8_lossy(&bytes));
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        RigMessage::Assistant { content, .. } => {
            let mut out = String::new();
            for part in content.iter() {
                match part {
                    AssistantContent::Text(text) => out.push_str(&text.text),
                    AssistantContent::ToolCall(call) => {
                        out.push_str(&call.function.name);
                        out.push_str(&call.function.arguments.to_string());
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// Estimate production prompt tokens from the ACTUAL text content of the
/// system preamble, history (by role), and tool definitions. Uses a
/// bytes-per-4 heuristic tagged as [`UsageSource::ByteEstimated`] with low
/// confidence. Prompt bodies are concatenated in memory only; never persisted.
fn estimate_production_tokens(
    system: Option<&str>,
    history: &[RigMessage],
    tools: &[ToolDefinition],
) -> u64 {
    let mut blob = String::new();
    if let Some(system) = system {
        blob.push_str(system);
    }
    for message in history {
        blob.push_str(&rig_message_text(message));
    }
    for tool in tools {
        blob.push_str(&tool.name);
        blob.push_str(&tool.description);
        if let Ok(schema) = serde_json::to_string(&tool.parameters) {
            blob.push_str(&schema);
        }
    }
    (blob.len() as u64).div_ceil(4)
}

/// Stable-prefix digest of a production request. Uses the shared plugin-prompts
/// canonicalizer over System + ToolDefinitions segments so that tool
/// definition changes (add/remove/rename) move the digest, matching how a
/// provider prompt cache would see them.
fn production_prefix_digest(system: Option<&str>, tools: &[ToolDefinition]) -> [u8; 32] {
    let mut segments: Vec<PromptSegment> = Vec::new();
    if let Some(system) = system {
        segments.push(PromptSegment::new(
            SegmentKind::System,
            system,
            SegmentBoundary::default(),
        ));
    }
    if !tools.is_empty() {
        let tool_text = tools
            .iter()
            .map(|t| {
                let schema = serde_json::to_string(&t.parameters).unwrap_or_default();
                format!("{}|{}|{}", t.name, t.description, schema)
            })
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        segments.push(PromptSegment::new(
            SegmentKind::ToolDefinitions,
            tool_text,
            SegmentBoundary::default(),
        ));
    }
    if segments.is_empty() {
        return [0u8; 32];
    }
    plugin_prompts::stable_prefix_digest(&segments)
}

/// Deterministic candidate shadow projection: the deterministic prompt the
/// shadow planner *would* send, reconstructed purely from the working-context
/// snapshot. Side-channel only — never sent to the model.
///
/// It keeps the SAME stable framing as production (system preamble + tool
/// schemas via the same [`production_prefix_digest`] canonicalizer), then
/// replaces the raw dynamic history tail with an explicit WC task table:
/// goal / constraints / plan / next_actions / decisions / blockers /
/// unresolved_effects / open_questions, plus refs by id + digest only (never
/// embedded bodies). Every section is delimited by an explicit
/// `---SECTION:name---` marker so adjacent fields cannot splice ambiguously.
/// Token counting uses the SAME byte/4 estimator as production.
struct CandidateProjection {
    token_estimate: u64,
    /// Stable prefix digest (system + tool schemas), identical framing to
    /// production so candidate-vs-production compares apples to apples.
    stable_prefix_digest: [u8; 32],
}

fn push_section(blob: &mut String, name: &str, body: &str) {
    blob.push_str("\n---SECTION:");
    blob.push_str(name);
    blob.push_str("---\n");
    blob.push_str(body);
}

fn build_candidate_view(
    snapshot: &miumiu_contracts::WorkingContextSnapshot,
    system: Option<&str>,
    tools: &[ToolDefinition],
) -> CandidateProjection {
    let mut blob = String::new();
    if let Some(system) = system {
        push_section(&mut blob, "system", system);
    }
    push_section(&mut blob, "goal", snapshot.goal.as_deref().unwrap_or(""));
    push_section(&mut blob, "constraints", &snapshot.constraints.join("\n"));
    let plan = snapshot
        .plan
        .iter()
        .map(|s| format!("{}:{} [{:?}]", s.id, s.description, s.status))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "plan", &plan);
    let next_actions = snapshot
        .next_actions
        .iter()
        .map(|a| format!("{}:{} [{:?}]", a.id, a.description, a.priority))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "next_actions", &next_actions);
    let decisions = snapshot
        .decisions
        .iter()
        .map(|d| format!("{}:{} -> {}", d.id, d.title, d.chosen))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "decisions", &decisions);
    let blockers = snapshot
        .blockers
        .iter()
        .map(|b| format!("{}:{}", b.id, b.description))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "blockers", &blockers);
    let unresolved = snapshot
        .unresolved_effects
        .iter()
        .map(|e| format!("{}:{} [{:?}]", e.effect_id, e.description, e.status))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "unresolved_effects", &unresolved);
    push_section(
        &mut blob,
        "open_questions",
        &snapshot.open_questions.join("\n"),
    );
    // Refs: id + kind only, never embedded bodies.
    let artifact_refs = snapshot
        .artifact_refs
        .iter()
        .map(|r| format!("{}:{}", r.id, r.kind))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "artifact_refs", &artifact_refs);
    let history_refs = snapshot
        .history_refs
        .iter()
        .map(|r| format!("{}#{}", r.turn_id, r.sequence))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "history_refs", &history_refs);
    let memory_refs = snapshot
        .memory_refs
        .iter()
        .map(|m| format!("{}:{}", m.memory_id, m.kind))
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "memory_refs", &memory_refs);
    // Tool schemas are part of the stable framing, same as production.
    let tool_text = tools
        .iter()
        .map(|t| {
            let schema = serde_json::to_string(&t.parameters).unwrap_or_default();
            format!("{}|{}|{}", t.name, t.description, schema)
        })
        .collect::<Vec<_>>()
        .join("\n");
    push_section(&mut blob, "tool_definitions", &tool_text);

    let token_estimate = (blob.len() as u64).div_ceil(4);
    let stable_prefix_digest = production_prefix_digest(system, tools);
    CandidateProjection {
        token_estimate,
        stable_prefix_digest,
    }
}

/// Decode a 64-char blake3 hex string into raw bytes. A malformed digest is
/// returned as `None` rather than silently mis-recorded.
fn digest_hex_bytes(hex: &str) -> Option<[u8; 32]> {
    fn nibble(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in bytes.chunks(2).enumerate() {
        out[i] = nibble(chunk[0])? << 4 | nibble(chunk[1])?;
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
fn capture_pending_shadow(
    params: &AgentRunParams,
    iteration: u32,
    system: Option<&str>,
    history: &[RigMessage],
    tools: &[ToolDefinition],
) -> PendingShadowIteration {
    let segment_digests = production_segment_digests(system, history, tools);
    // Real token estimate from actual prompt content (bytes / 4), tagged as
    // ByteEstimated. No hash-length substitution.
    let production_tokens = estimate_production_tokens(system, history, tools);
    let run_id = params
        .run_context
        .as_ref()
        .map(|run| run.run_id.clone())
        .unwrap_or_default();

    // Read the working-context snapshot for candidate projection and wc metadata.
    let snapshot = params.context.as_ref().and_then(|turn| {
        turn.coordinator
            .working_context_snapshot(&run_id)
            .ok()
            .flatten()
    });

    let (wc_revision, wc_watermark) = match &snapshot {
        Some(snap) => (snap.revision, snap.watermark.clone()),
        None => (0, String::new()),
    };

    // Production stable prefix (system + tool schemas). The dynamic history
    // tail never enters it. Record it against the run control to derive the
    // consecutive-production stability (this vs the previous production dispatch).
    let production_prefix_digest = production_prefix_digest(system, tools);
    let prefix_stable = params
        .control
        .note_production_prefix(production_prefix_digest);

    // Shadow candidate projection: only when the planner is enabled AND a
    // snapshot is available. Without a snapshot the candidate is genuinely
    // absent — represented as `None`, never as a fabricated 0 / Stable.
    let (shadow_tokens, token_delta, candidate_prefix) = if params.shadow_planner_enabled {
        match &snapshot {
            Some(snap) => {
                let candidate = build_candidate_view(snap, system, tools);
                let delta = candidate.token_estimate as i64 - production_tokens as i64;
                // Candidate-vs-production: same stable framing -> equal digests
                // means the projection reproduced system+tools faithfully.
                let candidate_stability =
                    if candidate.stable_prefix_digest == production_prefix_digest {
                        PrefixStability::Stable
                    } else {
                        PrefixStability::Changed
                    };
                (
                    Some(candidate.token_estimate),
                    Some(delta),
                    candidate_stability,
                )
            }
            None => (None, None, PrefixStability::Unavailable),
        }
    } else {
        // Shadow toggle off: no candidate at all.
        (None, None, PrefixStability::Unavailable)
    };

    // Memory digests: surface this run's latest MMDB recall. The side-channel
    // keeps digests bound to run_id and non-draining, so a run with no recall
    // records None rather than a fabricated digest.
    let (memory_query_digest, memory_content_digest) = params
        .context
        .as_ref()
        .and_then(|turn| turn.coordinator.latest_recall_digest(&run_id))
        .map(|entry| {
            (
                digest_hex_bytes(&entry.query_digest),
                digest_hex_bytes(&entry.content_digest),
            )
        })
        .unwrap_or((None, None));

    PendingShadowIteration {
        iteration,
        production_prefix_digest,
        production_tokens,
        shadow_tokens,
        token_delta,
        prefix_stable,
        candidate_prefix,
        memory_query_digest,
        memory_content_digest,
        wc_revision,
        wc_watermark,
        started_at: tokio::time::Instant::now(),
        segment_digests,
    }
}

/// The everything-needed-to-finalize bundle. Held by [`PendingShadowGuard`] so
/// the RAII drop path can still build a terminal record without a live
/// [`AgentRunParams`] borrow.
struct GuardInner {
    sink: Arc<dyn ShadowIterationSink>,
    pending: PendingShadowIteration,
    run_id: String,
    model_id: String,
    provider_id: String,
}

/// RAII guard around one in-flight shadow dispatch. Ensures every attempt —
/// success, error, cancellation, or an unanticipated early `?` — still lands a
/// terminal [`ShadowIterationRecord`] exactly once. On explicit `finish(...)`
/// the inner state is taken out and `Drop` becomes a no-op. On `Drop` with the
/// state still present (the only way that happens is the whole agent future was
/// dropped mid-flight by the caller) it records the attempt as
/// [`IterationStatus::Cancelled`].
struct PendingShadowGuard {
    inner: Option<GuardInner>,
}

impl PendingShadowGuard {
    fn new(inner: Option<GuardInner>) -> Self {
        Self { inner }
    }

    /// Whether the guard still holds an unfinalized pending record.
    fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Finalize this dispatch now, consuming the pending record so `Drop` cannot
    /// double-record. `compact_delta` is computed by the caller from the shared
    /// compaction counters.
    fn finish(
        &mut self,
        model_usage: Option<ModelUsage>,
        ttft_ms: Option<u64>,
        compacted_messages: u64,
        recorded_compacted: &mut u64,
        status: IterationStatus,
    ) {
        if let Some(inner) = self.inner.take() {
            let compact_delta = compacted_messages.saturating_sub(*recorded_compacted) as i64;
            *recorded_compacted = compacted_messages;
            finalize_shadow_iteration(&inner, model_usage, ttft_ms, compact_delta, status);
        }
    }
}

impl Drop for PendingShadowGuard {
    fn drop(&mut self) {
        // Only reachable when the dispatch was never explicitly finalized: the
        // enclosing agent future was dropped mid-flight (caller cancellation).
        // Record it as Cancelled so the side-channel still has a unique terminal.
        if let Some(inner) = self.inner.take() {
            finalize_shadow_iteration(&inner, None, None, 0, IterationStatus::Cancelled);
        }
    }
}

/// Map a prefix-availability enum to its metric name. `Unavailable` is NOT
/// collapsed into a bool: it has its own counter so "no comparison possible"
/// stays distinct from "Stable".
fn prefix_metric_name(field: &'static str, stability: PrefixStability) -> &'static str {
    match stability {
        PrefixStability::Stable => match field {
            "consecutive" => "shadow.planner.prefix.stable",
            _ => "shadow.planner.candidate_prefix.stable",
        },
        PrefixStability::Changed => match field {
            "consecutive" => "shadow.planner.prefix.changed",
            _ => "shadow.planner.candidate_prefix.changed",
        },
        PrefixStability::Unavailable => match field {
            "consecutive" => "shadow.planner.prefix.unavailable",
            _ => "shadow.planner.candidate_prefix.unavailable",
        },
    }
}

/// Finalize a pending shadow record. Never panics on the production path: any
/// sink error is logged and swallowed (after the write-failure counter fires).
fn finalize_shadow_iteration(
    inner: &GuardInner,
    model_usage: Option<ModelUsage>,
    ttft_ms: Option<u64>,
    compact_delta: i64,
    status: IterationStatus,
) {
    if let Err(err) =
        try_finalize_shadow_iteration(inner, model_usage, ttft_ms, compact_delta, status)
    {
        tracing::warn!(error = %err, "shadow iteration finalize failed (non-fatal)");
    }
}

#[allow(clippy::too_many_arguments)]
fn try_finalize_shadow_iteration(
    inner: &GuardInner,
    model_usage: Option<ModelUsage>,
    ttft_ms: Option<u64>,
    compact_delta: i64,
    status: IterationStatus,
) -> anyhow::Result<()> {
    let total_latency_ms = inner.pending.started_at.elapsed().as_millis() as u64;
    // On a failure before any usage was observed, attach a placeholder usage so
    // the record still carries a non-empty model_id/provider_id. Token counts
    // are 0 and cache_status is NotReported (never a fabricated Hit/Miss).
    let model_usage = model_usage.unwrap_or_else(|| ModelUsage {
        tokens: TokenUsage::default(),
        model_id: inner.model_id.clone(),
        provider_id: inner.provider_id.clone(),
        cache_status: Some(CacheStatus::NotReported),
    });
    // Per-dispatch cache status, taken from THIS call's usage — never derived
    // from the cumulative run summary.
    let cache_status = model_usage.cache_status.unwrap_or(CacheStatus::NotReported);

    let recorded_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|epoch| epoch.as_millis() as i64)
        .unwrap_or(0);

    let record = ShadowIterationRecord {
        run_id: inner.run_id.clone(),
        iteration: inner.pending.iteration,
        segment_digests: inner.pending.segment_digests.clone(),
        token_estimate_production: inner.pending.production_tokens,
        token_estimate_shadow: inner.pending.shadow_tokens,
        token_delta: inner.pending.token_delta,
        token_source: UsageSource::ByteEstimated,
        stable_prefix_digest: inner.pending.production_prefix_digest,
        prefix_stable: inner.pending.prefix_stable,
        candidate_prefix: inner.pending.candidate_prefix,
        compact_delta,
        wc_revision: inner.pending.wc_revision,
        wc_watermark: inner.pending.wc_watermark.clone(),
        memory_query_digest: inner.pending.memory_query_digest,
        memory_content_digest: inner.pending.memory_content_digest,
        cache_status,
        recorded_at_ms,
        model_usage: Some(model_usage.clone()),
        ttft_ms,
        total_latency_ms: Some(total_latency_ms),
        status,
    };

    // Persist. A durable-store failure is non-fatal but gets its OWN counter +
    // trace error so it is observable; it must NOT suppress the per-call metrics.
    let persist_result = inner.sink.record_iteration(record.clone());
    if let Err(error) = &persist_result {
        inner
            .sink
            .observe_metric("shadow.record.write_failure", 1.0, &[]);
        tracing::error!(
            error = %error,
            run_id = %record.run_id,
            iteration = record.iteration,
            "shadow iteration persistence failed"
        );
    }

    // Per-call metrics, emitted exactly once at finalize regardless of whether
    // persistence succeeded.
    let label = match cache_status {
        CacheStatus::Hit => "llm.cache.hit",
        CacheStatus::Miss => "llm.cache.miss",
        CacheStatus::NotReported => "llm.cache.not_reported",
    };
    inner.sink.observe_metric(label, 1.0, &[]);
    if let Some(ttft) = ttft_ms {
        inner.sink.observe_metric("llm.ttft_ms", ttft as f64, &[]);
    }
    inner
        .sink
        .observe_metric("llm.latency_ms", total_latency_ms as f64, &[]);
    if let Some(cached) = model_usage.tokens.cached_input_tokens {
        if cached > 0 {
            inner
                .sink
                .observe_metric("llm.cached_input_tokens", cached as f64, &[]);
        }
    }
    if let Some(reasoning) = model_usage.tokens.reasoning_tokens {
        if reasoning > 0 {
            inner
                .sink
                .observe_metric("llm.reasoning_tokens", reasoning as f64, &[]);
        }
    }
    if let Some(delta) = record.token_delta {
        inner
            .sink
            .observe_metric("shadow.planner.tokens.delta", delta as f64, &[]);
    }
    inner.sink.observe_metric(
        prefix_metric_name("consecutive", record.prefix_stable),
        1.0,
        &[],
    );
    inner.sink.observe_metric(
        prefix_metric_name("candidate", record.candidate_prefix),
        1.0,
        &[],
    );

    persist_result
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
    crate::compact::compact_history_with_policy(history, max_messages, max_tokens)
}

fn merge_compaction_summary(summary: &mut Option<String>, dropped: &[RigMessage]) {
    if dropped.is_empty() {
        return;
    }
    let addition = crate::compact::local_compact_summary(dropped);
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
    if crate::helpers::is_likely_truncated(output_tokens, model_output_limit) {
        return StopReason::Length;
    }

    StopReason::Stop
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::features::{FeatureId, FeatureScopeId, WORKSPACE_READ};
    use miumiu_contracts::tools::ToolEffectContract;
    use plugin_tools::types::{Tool, ToolHandler};
    use plugin_tools::ToolRegistry;
    use rig_core::test_utils::{MockCompletionModel, MockStreamEvent};
    use serde_json::json;

    struct EchoHandler;

    #[async_trait::async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(
            &self,
            input: &serde_json::Value,
            _context: &plugin_tools::ToolInvocationContext,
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
                    memory_exposure: miumiu_contracts::tools::MemoryExposureContract::none(),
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
            feature_snapshot: Arc::new(miumiu_contracts::features::standard_snapshot()),
            run_context: None,
            context: None,
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            explicit_context_budget: None,
            shadow_planner_enabled: false,
            shadow_sink: None,
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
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
            registration: Arc<Mutex<Option<plugin_tools::ToolRegistration>>>,
            old_calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl ToolHandler for ReplaceDuringCall {
            async fn execute(
                &self,
                _input: &serde_json::Value,
                _context: &plugin_tools::ToolInvocationContext,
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
                        memory_exposure: miumiu_contracts::tools::MemoryExposureContract::none(),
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
                        memory_exposure: miumiu_contracts::tools::MemoryExposureContract::none(),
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

    // --- Rich usage extraction (NotReported / Miss / Hit three states) -------

    fn usage_response(
        cached_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
    ) -> serde_json::Value {
        let mut input_details = serde_json::json!({});
        if let Some(c) = cached_tokens {
            input_details["cached_tokens"] = serde_json::json!(c);
        }
        let mut output_details = serde_json::json!({});
        if let Some(r) = reasoning_tokens {
            output_details["reasoning_tokens"] = serde_json::json!(r);
        }
        serde_json::json!({
            "usage": {
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "input_tokens_details": input_details,
                "output_tokens_details": output_details,
            }
        })
    }

    #[test]
    fn rich_usage_not_reported_when_cached_absent() {
        let resp = usage_response(None, None);
        let (tokens, model_usage) =
            rich_usage_from_stream(Some(&resp), "m", "p").expect("rich usage present");
        // Provider omitted cached_tokens => None (NOT Some(0)) => NotReported.
        assert_eq!(tokens.cached_input_tokens, None);
        assert_eq!(model_usage.cache_status, Some(CacheStatus::NotReported));
    }

    #[test]
    fn rich_usage_miss_when_cached_zero() {
        let resp = usage_response(Some(0), None);
        let (tokens, model_usage) =
            rich_usage_from_stream(Some(&resp), "m", "p").expect("rich usage present");
        assert_eq!(tokens.cached_input_tokens, Some(0));
        assert_eq!(model_usage.cache_status, Some(CacheStatus::Miss));
    }

    #[test]
    fn rich_usage_hit_when_cached_positive() {
        let resp = usage_response(Some(7), Some(3));
        let (tokens, model_usage) =
            rich_usage_from_stream(Some(&resp), "m", "p").expect("rich usage present");
        assert_eq!(tokens.cached_input_tokens, Some(7));
        assert_eq!(tokens.reasoning_tokens, Some(3));
        assert_eq!(model_usage.cache_status, Some(CacheStatus::Hit));
    }

    #[test]
    fn rich_usage_none_when_no_scalar_tokens() {
        // Empty usage object => caller falls back to rig typed extraction.
        let resp = serde_json::json!({ "usage": {} });
        assert!(rich_usage_from_stream(Some(&resp), "m", "p").is_none());
        assert!(rich_usage_from_stream(None::<&serde_json::Value>, "m", "p").is_none());
    }

    // --- sum_usage None semantics -------------------------------------------

    #[test]
    fn sum_usage_none_plus_some_stays_none() {
        let left = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            total_tokens: 15,
            cached_input_tokens: None,
            ..Default::default()
        };
        let right = TokenUsage {
            input_tokens: 3,
            output_tokens: 2,
            total_tokens: 5,
            cached_input_tokens: Some(4),
            ..Default::default()
        };
        let summed = sum_usage(&left, &right);
        // None + Some(4) must NOT become Some(4) or Some(0).
        assert_eq!(summed.cached_input_tokens, None);
        assert_eq!(summed.input_tokens, 13);
    }

    #[test]
    fn sum_usage_some_plus_some_adds() {
        let mk = |cached: Option<u64>| TokenUsage {
            input_tokens: 1,
            output_tokens: 1,
            total_tokens: 2,
            cached_input_tokens: cached,
            ..Default::default()
        };
        let summed = sum_usage(&mk(Some(3)), &mk(Some(4)));
        assert_eq!(summed.cached_input_tokens, Some(7));
    }

    #[test]
    fn sum_usage_none_plus_none_stays_none() {
        let mk = || TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            cached_input_tokens: None,
            ..Default::default()
        };
        assert_eq!(sum_usage(&mk(), &mk()).cached_input_tokens, None);
    }

    // --- P0-A: accumulator must not start as an all-None TokenUsage ----------
    //
    // The accumulator used to be `Mutex<TokenUsage::default()>`, whose optional
    // cache fields are all `None`. `record_usage` then folded the incoming
    // usage with `.zip()`, so the *first* `record_usage(Some(cached))` was
    // `None.zip(Some(cached)) == None` and every later call stayed `None`
    // forever. The accumulator must instead be `Option<TokenUsage>`: the first
    // observation seeds it verbatim, subsequent observations sum onto it.

    #[test]
    fn record_usage_seeds_on_first_call_then_sums() {
        let control = AgentRunControl::new(AgentRunBudget::default());
        control.record_usage(TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            total_tokens: 12,
            cached_input_tokens: Some(10),
            ..Default::default()
        });
        control.record_usage(TokenUsage {
            input_tokens: 4,
            output_tokens: 1,
            total_tokens: 5,
            cached_input_tokens: Some(20),
            ..Default::default()
        });
        let total = control.usage();
        assert_eq!(total.input_tokens, 14);
        assert_eq!(total.output_tokens, 3);
        assert_eq!(total.total_tokens, 17);
        assert_eq!(
            total.cached_input_tokens,
            Some(30),
            "first observation's cache detail was swallowed by the None accumulator"
        );
    }

    #[test]
    fn cache_status_summary_folds_hit_miss_not_reported() {
        let control = AgentRunControl::new(AgentRunBudget::default());
        control.record_model_usage(ModelUsage {
            tokens: TokenUsage::default(),
            model_id: String::new(),
            provider_id: String::new(),
            cache_status: Some(CacheStatus::Hit),
        });
        control.record_model_usage(ModelUsage {
            tokens: TokenUsage::default(),
            model_id: String::new(),
            provider_id: String::new(),
            cache_status: Some(CacheStatus::Hit),
        });
        control.record_model_usage(ModelUsage {
            tokens: TokenUsage::default(),
            model_id: String::new(),
            provider_id: String::new(),
            cache_status: Some(CacheStatus::Miss),
        });
        let summary = control.cache_status_summary();
        assert_eq!(summary.hit_count, 2);
        assert_eq!(summary.miss_count, 1);
        assert_eq!(summary.not_reported_count, 0);
        assert_eq!(summary.total(), 3);
    }

    // --- Shadow planner side-channel wiring ----------------------------------

    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct CapturingShadowSink {
        records: StdMutex<Vec<ShadowIterationRecord>>,
        metrics: StdMutex<Vec<(String, f64)>>,
    }

    impl ShadowIterationSink for CapturingShadowSink {
        fn record_iteration(&self, record: ShadowIterationRecord) -> anyhow::Result<()> {
            self.records.lock().unwrap().push(record);
            Ok(())
        }
        fn observe_metric(&self, name: &str, value: f64, _labels: &[(String, String)]) {
            self.metrics.lock().unwrap().push((name.to_string(), value));
        }
    }

    fn shadow_params(sink: Arc<dyn ShadowIterationSink>) -> AgentRunParams {
        let (_tx, _rx) = broadcast::channel(8);
        let prompt = RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "hello".to_string(),
            })),
        };
        let mut p = params(Vec::new(), prompt, false, _tx);
        p.run_context = Some(RunContext::chat(
            "thread-1",
            &miumiu_contracts::features::standard_snapshot(),
        ));
        p.shadow_planner_enabled = true;
        p.shadow_sink = Some(sink);
        p
    }

    fn shadow_run_params(
        sink: Arc<dyn ShadowIterationSink>,
        shadow_on: bool,
    ) -> (AgentRunParams, tokio::sync::broadcast::Sender<AgentEvent>) {
        let (tx, _rx) = broadcast::channel::<AgentEvent>(16);
        let prompt = RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "please reply".to_string(),
            })),
        };
        let mut p = params(Vec::new(), prompt, false, tx.clone());
        p.run_context = Some(RunContext::chat(
            "thread-shadow",
            &miumiu_contracts::features::standard_snapshot(),
        ));
        p.shadow_planner_enabled = shadow_on;
        // Sink is always attached: base telemetry (usage/digests/TTFT/latency)
        // is recorded on every dispatch regardless of the shadow toggle.
        p.shadow_sink = Some(sink);
        (p, tx)
    }

    // --- Blocker 1: byte-exact on/off production request -------------------
    //
    // The shadow side-channel must NEVER alter the production HTTP request.
    // With IDENTICAL prepared inputs (fixed system prompt, fixed user prompt,
    // fixed run_id injected explicitly via `RunContext::external` -- never a
    // global env var), dispatching once with shadow recording fully OFF and
    // once with it ON must produce byte-identical request bodies. This replaces
    // the old `semantic_normalize_pair` oracle, which erased EVERY divergent
    // token and therefore silently green-lit real instruction/model/input drift.
    #[tokio::test]
    async fn shadow_on_off_produces_byte_identical_production_request() {
        let model_off = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("a reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let model_on = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("a reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let sink_on = Arc::new(CapturingShadowSink::default());

        let (tx_off, _rx_off) = broadcast::channel::<AgentEvent>(16);
        let (tx_on, _rx_on) = broadcast::channel::<AgentEvent>(16);
        let prompt = RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "please reply".to_string(),
            })),
        };

        let mut p_off = params(Vec::new(), prompt.clone(), false, tx_off);
        let mut p_on = params(Vec::new(), prompt, false, tx_on);
        // Deterministic execution identity via DI (not a global env var): both
        // runs share the same fixed run_id so no per-run UUID can perturb the
        // captured production request.
        let fixed = RunContext::external(
            "thread-byte",
            "fixed-run-id-byte-exact-0001",
            &miumiu_contracts::features::standard_snapshot(),
        );
        p_off.run_context = Some(fixed.clone());
        p_on.run_context = Some(fixed);
        // OFF: no sink, planner off.
        p_off.shadow_planner_enabled = false;
        p_off.shadow_sink = None;
        // ON: sink attached, planner on.
        p_on.shadow_planner_enabled = true;
        p_on.shadow_sink = Some(sink_on.clone());

        run_agent_with_model(model_off.clone(), p_off)
            .await
            .expect("off run");
        run_agent_with_model(model_on.clone(), p_on)
            .await
            .expect("on run");

        let reqs_off = model_off.requests();
        let reqs_on = model_on.requests();
        assert_eq!(reqs_off.len(), 1, "off: exactly one dispatch");
        assert_eq!(reqs_on.len(), 1, "on: exactly one dispatch");

        // Byte-exact: serialize the captured production request to JSON bytes.
        let bytes_off = serde_json::to_vec(&reqs_off[0]).expect("serialize off");
        let bytes_on = serde_json::to_vec(&reqs_on[0]).expect("serialize on");
        assert_eq!(
            bytes_off, bytes_on,
            "shadow on/off MUST emit byte-identical production request bodies;              the shadow channel must never perturb the wire request"
        );

        // Usage is still recorded when shadow is on (side-channel, never the wire).
        let records = sink_on.records.lock().unwrap();
        assert_eq!(
            records.len(),
            1,
            "on: exactly one shadow iteration recorded through the sink"
        );
    }

    // --- P0-B: shadow records the REAL production request, per iteration -----

    #[tokio::test]
    async fn shadow_record_carries_real_production_segments() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("a reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        let system_prompt = params.system_prompt.clone().unwrap();
        run_agent_with_model(model, params).await.expect("run");

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1, "expected exactly one shadow record");
        let rec = &records[0];
        // Segments come from the REAL request, not an empty snapshot.
        let system_seg = rec
            .segment_digests
            .iter()
            .find(|seg| seg.kind == "system")
            .expect("production system segment missing");
        assert_eq!(
            system_seg.digest,
            *blake3::hash(system_prompt.as_bytes()).as_bytes(),
            "system segment digest must hash the real system preamble"
        );
        assert!(
            rec.segment_digests.iter().any(|seg| seg.kind == "user"),
            "history user segment missing"
        );
        // Per-dispatch terminal state must be populated.
        assert_eq!(rec.status, IterationStatus::Success);
        assert!(rec.model_usage.is_some());
        assert!(rec.total_latency_ms.is_some());
    }

    #[tokio::test]
    async fn shadow_records_are_per_iteration_with_unique_keys() {
        // Two dispatches: a tool call, then a final text reply.
        let turns = [
            vec![
                MockStreamEvent::tool_call("call-1", "echo", json!({"text": "hi"})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("done"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ];
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns(turns);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 2, "one record per dispatch, not one per run");
        // Iteration keys are run-wide unique (the global model_iterations ordinal).
        assert_eq!(records[0].iteration, 1);
        assert_eq!(records[1].iteration, 2);
        // Each record carries its OWN usage, not a cumulative summary.
        assert!(records[0].model_usage.is_some());
        assert!(records[1].model_usage.is_some());
        assert_ne!(records[0].run_id, String::new());
    }

    #[tokio::test]
    async fn shadow_first_sample_prefix_unavailable_then_stable() {
        let turns = [
            vec![
                MockStreamEvent::tool_call("c1", "echo", json!({"text": "x"})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("second"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ];
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns(turns);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 2, "tool call must force a second dispatch");
        // Consecutive-production prefix stability: the FIRST dispatch has no
        // prior request, so it is Unavailable (never fabricated as Stable). The
        // second dispatch compares against the first's stable prefix (same system
        // + tools) and is therefore Stable.
        assert_eq!(records[0].prefix_stable, PrefixStability::Unavailable);
        assert_eq!(records[1].prefix_stable, PrefixStability::Stable);
        // No working-context snapshot -> candidate is absent, not a fabricated 0.
        assert_eq!(records[0].candidate_prefix, PrefixStability::Unavailable);
        assert_eq!(records[0].token_estimate_shadow, None);
        assert_eq!(records[0].token_delta, None);
        // Token estimates reflect real prompt content (not hash length).
        assert!(records[0].token_estimate_production > 0);
    }

    #[tokio::test]
    async fn shadow_failed_stream_records_error_terminal() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("partial"),
            MockStreamEvent::error("boom"),
        ]]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        let _ = run_agent_with_model(model, params).await; // expected to error

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1, "a failed dispatch must still be recorded");
        assert_eq!(records[0].status, IterationStatus::Error);
        assert!(records[0].total_latency_ms.is_some());
    }

    // --- Item 2: every attempt has a unique terminal state ------------------

    /// A model that never has a scripted streaming turn: `request.stream()`
    /// returns Err up front (modelling an HTTP non-2xx / connection-refused).
    /// The `?` at the old call site used to bypass finalize; now this attempt
    /// must still land an Error record carrying model/provider ids.
    #[tokio::test]
    async fn shadow_request_stream_error_records_error_terminal() {
        let sink = Arc::new(CapturingShadowSink::default());
        // No stream turns -> stream() itself errors before any SSE bytes.
        let model = MockCompletionModel::default();
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        let _ = run_agent_with_model(model, params).await; // expected to error

        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1, "stream() error must still be recorded");
        assert_eq!(records[0].status, IterationStatus::Error);
        // Failure still carries model/provider ids (placeholder usage).
        let usage = records[0].model_usage.as_ref().expect("usage placeholder");
        assert!(!usage.model_id.is_empty());
        assert!(!usage.provider_id.is_empty());
        assert!(records[0].total_latency_ms.is_some());
    }

    /// Dropping the in-flight guard without an explicit finish records the
    /// attempt as Cancelled (the RAII safety net for caller drop-future).
    #[test]
    fn dropped_guard_records_cancelled_terminal() {
        let sink = Arc::new(CapturingShadowSink::default());
        let inner = GuardInner {
            sink: sink.clone(),
            pending: PendingShadowIteration {
                iteration: 9,
                segment_digests: Vec::new(),
                production_prefix_digest: [1u8; 32],
                production_tokens: 10,
                shadow_tokens: None,
                token_delta: None,
                prefix_stable: PrefixStability::Unavailable,
                candidate_prefix: PrefixStability::Unavailable,
                memory_query_digest: None,
                memory_content_digest: None,
                wc_revision: 0,
                wc_watermark: String::new(),
                started_at: tokio::time::Instant::now(),
            },
            run_id: "run-cancel".into(),
            model_id: "m".into(),
            provider_id: "p".into(),
        };
        // The guard is dropped without ever calling finish: this is the
        // "caller dropped the future mid-flight" path.
        {
            let _guard = PendingShadowGuard::new(Some(inner));
        }
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1, "dropped guard must record exactly once");
        assert_eq!(records[0].status, IterationStatus::Cancelled);
        assert_eq!(records[0].run_id, "run-cancel");
    }

    /// Explicit finish then drop must NOT double-record.
    #[test]
    fn guard_finish_then_drop_records_once() {
        let sink = Arc::new(CapturingShadowSink::default());
        let inner = GuardInner {
            sink: sink.clone(),
            pending: PendingShadowIteration {
                iteration: 3,
                segment_digests: Vec::new(),
                production_prefix_digest: [2u8; 32],
                production_tokens: 5,
                shadow_tokens: None,
                token_delta: None,
                prefix_stable: PrefixStability::Unavailable,
                candidate_prefix: PrefixStability::Unavailable,
                memory_query_digest: None,
                memory_content_digest: None,
                wc_revision: 0,
                wc_watermark: String::new(),
                started_at: tokio::time::Instant::now(),
            },
            run_id: "run-once".into(),
            model_id: "m".into(),
            provider_id: "p".into(),
        };
        let mut recorded_compacted = 0u64;
        {
            let mut guard = PendingShadowGuard::new(Some(inner));
            guard.finish(
                None,
                None,
                0,
                &mut recorded_compacted,
                IterationStatus::Success,
            );
            assert!(!guard.is_active(), "finish must consume the inner state");
        }
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1, "finish + drop must not double-record");
        assert_eq!(records[0].status, IterationStatus::Success);
    }

    // --- Item 4: deterministic candidate view + prefix dual track ----------

    fn sample_snapshot() -> miumiu_contracts::WorkingContextSnapshot {
        use miumiu_contracts::working_context::*;
        miumiu_contracts::WorkingContextSnapshot {
            version: 1,
            revision: 3,
            watermark: "3:abc".into(),
            created_at_ms: 0,
            goal: Some("ship phase 2".into()),
            constraints: vec!["no creds".into()],
            plan: vec![PlanStep {
                id: "step-1".into(),
                description: "fix loops".into(),
                status: StepStatus::InProgress,
                depends_on: vec![],
            }],
            progress: ProgressSummary::default(),
            decisions: vec![],
            blockers: vec![Blocker {
                id: "block-1".into(),
                description: "waiting on review".into(),
                blocking_step_ids: vec![],
                since_ms: 0,
            }],
            open_questions: vec![],
            next_actions: vec![ActionItem {
                id: "act-1".into(),
                description: "write tests".into(),
                priority: ActionPriority::High,
                assigned_to: None,
            }],
            artifact_refs: vec![ArtifactRef {
                id: "art-1".into(),
                kind: "file".into(),
                uri: "/tmp/x".into(),
                description: None,
                content_digest: None,
            }],
            history_refs: vec![HistoryRef {
                turn_id: "turn-1".into(),
                sequence: 0,
                summary: None,
                timestamp_ms: 0,
            }],
            memory_refs: vec![MemoryRef {
                memory_id: "mem-1".into(),
                kind: "fact".into(),
                summary: None,
                source: None,
            }],
            unresolved_effects: vec![UnresolvedEffect {
                effect_id: "eff-1".into(),
                description: "deploy pending".into(),
                status: EffectStatus::Pending,
                since_ms: 0,
            }],
        }
    }

    #[test]
    fn candidate_view_is_delimited_deterministic_and_nonempty() {
        let snapshot = sample_snapshot();
        let tools = vec![ToolDefinition {
            name: "echo".into(),
            description: "echoes".into(),
            parameters: json!({"type": "object"}),
        }];
        let a = build_candidate_view(&snapshot, Some("system-prompt"), &tools);
        let b = build_candidate_view(&snapshot, Some("system-prompt"), &tools);
        // Deterministic: same input -> same estimate + prefix digest.
        assert_eq!(a.token_estimate, b.token_estimate);
        assert_eq!(a.stable_prefix_digest, b.stable_prefix_digest);
        // Candidate carries real content (goal/constraints/etc.) -> non-zero.
        assert!(a.token_estimate > 0);
        // Stable prefix matches the production framing (system + tools).
        assert_eq!(
            a.stable_prefix_digest,
            production_prefix_digest(Some("system-prompt"), &tools)
        );
    }

    #[test]
    fn candidate_view_reflects_section_content_separately() {
        // Two snapshots whose goal length differs materially; the delimited
        // per-section serialization must change the token estimate accordingly.
        let mut s1 = sample_snapshot();
        s1.goal = Some("tiny".into());
        let mut s2 = sample_snapshot();
        s2.goal = Some("this is a substantially longer goal that changes the byte count of the goal section on its own".into());
        let tools: Vec<ToolDefinition> = vec![];
        let v1 = build_candidate_view(&s1, None, &tools);
        let v2 = build_candidate_view(&s2, None, &tools);
        assert!(v1.token_estimate > 0 && v2.token_estimate > 0);
        assert!(
            v2.token_estimate > v1.token_estimate,
            "a longer goal section must raise the candidate token estimate"
        );
    }

    /// First dispatch: no prior production -> Unavailable. Second dispatch with
    /// a DIFFERENT tool set -> consecutive production prefix Changed.
    #[tokio::test]
    async fn consecutive_production_prefix_first_unavailable_then_stable() {
        use rig_core::completion::Usage;
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("c1", "echo", json!({"a":1})),
                MockStreamEvent::final_response(Usage::new()),
            ],
            vec![
                MockStreamEvent::text("final"),
                MockStreamEvent::final_response(Usage::new()),
            ],
        ]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].prefix_stable, PrefixStability::Unavailable);
        // Same system+tools across both dispatches -> second is Stable.
        assert_eq!(records[1].prefix_stable, PrefixStability::Stable);
    }

    // --- Item 5: per-finalize metrics + write-failure counter ----------------

    /// A sink whose persistence always fails. The run must not break, and the
    /// independent `shadow.record.write_failure` counter must fire while the
    /// per-call metrics are still emitted.
    #[derive(Default)]
    struct FailingShadowSink {
        records: StdMutex<Vec<ShadowIterationRecord>>,
        metrics: StdMutex<Vec<(String, f64)>>,
    }

    impl ShadowIterationSink for FailingShadowSink {
        fn record_iteration(&self, record: ShadowIterationRecord) -> anyhow::Result<()> {
            self.records.lock().unwrap().push(record);
            Err(anyhow::anyhow!("disk on fire"))
        }
        fn observe_metric(&self, name: &str, value: f64, _labels: &[(String, String)]) {
            self.metrics.lock().unwrap().push((name.to_string(), value));
        }
    }

    #[tokio::test]
    async fn write_failure_emits_counter_and_still_emits_metrics() {
        let sink = Arc::new(FailingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("ok"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        let _ = run_agent_with_model(model, params)
            .await
            .expect("run tolerates sink failure");

        let metrics = sink.metrics.lock().unwrap();
        // Persistence failure is counted independently...
        assert!(
            metrics
                .iter()
                .any(|(n, _)| n == "shadow.record.write_failure"),
            "write failure must be counted independently, got: {metrics:?}"
        );
        // ...but per-call metrics are STILL emitted (not skipped by `?`).
        assert!(
            metrics.iter().any(|(n, _)| n == "llm.cache.not_reported"),
            "cache metric must still emit even when persistence failed"
        );
        assert!(
            metrics.iter().any(|(n, _)| n == "llm.latency_ms"),
            "latency metric must still emit"
        );
    }

    #[tokio::test]
    async fn per_finalize_metrics_emit_exactly_once_per_dispatch() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([
            vec![
                MockStreamEvent::tool_call("c1", "echo", json!({"a":1})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("final"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");

        let metrics = sink.metrics.lock().unwrap();
        // Two dispatches -> two cache metric observations (one each).
        let cache_obs = metrics
            .iter()
            .filter(|(n, _)| *n == "llm.cache.not_reported")
            .count();
        assert_eq!(cache_obs, 2, "cache metric must fire once per finalize");
        // Latency histogram observed once per dispatch.
        let lat_obs = metrics
            .iter()
            .filter(|(n, _)| *n == "llm.latency_ms")
            .count();
        assert_eq!(lat_obs, 2);
    }

    // --- P0-C: usage recorded even when shadow is off -----------------------

    #[tokio::test]
    async fn shadow_disabled_still_records_usage_into_run() {
        use rig_core::completion::Usage;
        let mut usage = Usage::new();
        usage.input_tokens = 11;
        usage.output_tokens = 7;
        usage.total_tokens = 18;
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("no shadow"),
            MockStreamEvent::final_response(usage),
        ]]);
        let (params, _tx) = shadow_run_params(sink.clone(), false);
        let out = run_agent_with_model(model, params).await.expect("run");

        // Shadow off but sink present => base telemetry (usage/metrics/digests)
        // IS still persisted on every dispatch. The shadow toggle only controls
        // the optional candidate projection, not the record itself.
        let records = sink.records.lock().unwrap();
        assert_eq!(
            records.len(),
            1,
            "base telemetry must be recorded even when shadow is off"
        );
        assert!(records[0].total_latency_ms.is_some());
        // ...and per-call usage is still folded into the run output.
        assert!(
            !out.model_usages.is_empty(),
            "usage suppressed by shadow toggle"
        );
        assert_eq!(out.usage.input_tokens, 11);
        assert_eq!(out.usage.output_tokens, 7);
        assert_eq!(out.usage.total_tokens, 18);
    }

    #[test]
    fn shadow_iteration_record_has_no_prompt_body_field() {
        let rec = miumiu_storage_contracts::ShadowIterationRecord {
            run_id: "r".into(),
            iteration: 1,
            segment_digests: Vec::new(),
            token_estimate_production: 0,
            token_estimate_shadow: None,
            token_delta: None,
            token_source: UsageSource::ByteEstimated,
            stable_prefix_digest: [0u8; 32],
            prefix_stable: PrefixStability::Unavailable,
            candidate_prefix: PrefixStability::Unavailable,
            compact_delta: 0,
            wc_revision: 0,
            wc_watermark: String::new(),
            memory_query_digest: None,
            memory_content_digest: None,
            cache_status: CacheStatus::NotReported,
            recorded_at_ms: 0,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: IterationStatus::Success,
        };
        let json = serde_json::to_value(&rec).unwrap();
        for forbidden in ["prompt", "messages", "authorization", "apiKey", "api_key"] {
            assert!(
                !json.as_object().unwrap().contains_key(forbidden),
                "shadow record leaked field: {forbidden}"
            );
        }
    }

    /// Shadow on/off must be request-byte-identical: the side-channel only
    /// records metadata after the real request is sent. We run the identical
    /// turn twice — once with shadow disabled, once with shadow enabled + a
    /// capturing sink — and assert the recorded model requests are equal.
    #[tokio::test]
    async fn shadow_on_off_requests_are_byte_identical() {
        use rig_core::test_utils::MockCompletionModel;

        let turns = [vec![
            MockStreamEvent::text("a fixed reply"),
            MockStreamEvent::final_response_with_default_usage(),
        ]];

        // --- Run A: shadow disabled ---
        let model_off = MockCompletionModel::from_stream_turns(turns.clone());
        let model_off_probe = model_off.clone();
        let (tx_off, _rx_off) = broadcast::channel::<AgentEvent>(16);
        let prompt_off = RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "please reply".to_string(),
            })),
        };
        let mut params_off = params(Vec::new(), prompt_off, false, tx_off);
        params_off.run_context = Some(RunContext::chat(
            "thread-identical",
            &miumiu_contracts::features::standard_snapshot(),
        ));
        run_agent_with_model(model_off, params_off)
            .await
            .expect("shadow-off run");
        let requests_off = model_off_probe.requests();

        // --- Run B: shadow enabled with a capturing sink ---
        let model_on = MockCompletionModel::from_stream_turns(turns);
        let model_on_probe = model_on.clone();
        let sink: Arc<dyn ShadowIterationSink> = Arc::new(CapturingShadowSink::default());
        let (tx_on, _rx_on) = broadcast::channel::<AgentEvent>(16);
        let prompt_on = RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "please reply".to_string(),
            })),
        };
        let mut params_on = params(Vec::new(), prompt_on, false, tx_on);
        params_on.run_context = Some(RunContext::chat(
            "thread-identical",
            &miumiu_contracts::features::standard_snapshot(),
        ));
        params_on.shadow_planner_enabled = true;
        params_on.shadow_sink = Some(sink);
        run_agent_with_model(model_on, params_on)
            .await
            .expect("shadow-on run");
        let requests_on = model_on_probe.requests();

        // Both runs must issue the exact same wire requests.
        assert_eq!(
            requests_off.len(),
            requests_on.len(),
            "shadow changed the number of model calls"
        );
        // CompletionRequest does not derive PartialEq; compare deterministic
        // Debug rendering of the full wire requests.
        assert_eq!(
            format!("{requests_off:?}"),
            format!("{requests_on:?}"),
            "shadow on/off produced non-identical model requests"
        );
    }

    // --- Regression tests for the four shadow blockers ---------------------

    /// Blocker 1: token estimate must track actual prompt content length, not
    /// hash metadata size. Same segment structure, 100-char vs 10000-char input
    /// must yield a >=10x difference.
    #[test]
    fn token_estimate_tracks_real_content_length() {
        use rig_core::OneOrMany;
        let short_history = vec![RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "x".repeat(100),
            })),
        }];
        let long_history = vec![RigMessage::User {
            content: OneOrMany::one(UserContent::Text(rig_core::message::Text {
                text: "x".repeat(10_000),
            })),
        }];
        let short_tokens = estimate_production_tokens(Some("sys"), &short_history, &[]);
        let long_tokens = estimate_production_tokens(Some("sys"), &long_history, &[]);
        assert!(
            long_tokens >= short_tokens * 10,
            "token estimate did not scale with content: short={short_tokens} long={long_tokens}"
        );
    }

    /// Blocker 3: adding or changing a tool definition must move the stable
    /// prefix digest, not just the system prompt.
    #[test]
    fn prefix_digest_changes_when_tools_change() {
        let tools_a: Vec<ToolDefinition> = vec![ToolDefinition {
            name: "echo".into(),
            description: "echo text".into(),
            parameters: serde_json::json!({"type": "object"}),
        }];
        let tools_b: Vec<ToolDefinition> = vec![ToolDefinition {
            name: "search".into(),
            description: "search the web".into(),
            parameters: serde_json::json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        }];
        let digest_a = production_prefix_digest(Some("sys"), &tools_a);
        let digest_b = production_prefix_digest(Some("sys"), &tools_b);
        assert_ne!(
            digest_a, digest_b,
            "changing tool definitions did not change the prefix digest"
        );
        // Same tools, same system => same digest.
        let digest_a2 = production_prefix_digest(Some("sys"), &tools_a);
        assert_eq!(digest_a, digest_a2);
    }

    /// Blocker 4: shadow record must carry real model_id/provider_id (non-empty),
    /// not empty strings.
    #[tokio::test]
    async fn shadow_record_carries_model_and_provider_ids() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("hello"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        let usage = records[0]
            .model_usage
            .as_ref()
            .expect("model_usage present");
        assert!(!usage.model_id.is_empty(), "model_id must not be empty");
        assert!(
            !usage.provider_id.is_empty(),
            "provider_id must not be empty"
        );
    }

    /// Blocker 4: a failed dispatch must still produce a ShadowIterationRecord
    /// with status=Error.
    #[tokio::test]
    async fn shadow_off_still_records_failed_dispatch() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model =
            MockCompletionModel::from_stream_turns([vec![MockStreamEvent::error("network down")]]);
        // Shadow off but sink present.
        let (params, _tx) = shadow_run_params(sink.clone(), false);
        let _ = run_agent_with_model(model, params).await;
        let records = sink.records.lock().unwrap();
        assert_eq!(
            records.len(),
            1,
            "failed dispatch must be recorded even with shadow off"
        );
        assert_eq!(records[0].status, IterationStatus::Error);
        assert!(records[0].total_latency_ms.is_some());
    }

    /// Blocker 4: the final (last) dispatch must also be recorded, not dropped
    /// by early return paths.
    #[tokio::test]
    async fn shadow_records_final_dispatch() {
        let turns = [
            vec![
                MockStreamEvent::tool_call("c1", "echo", json!({"text": "x"})),
                MockStreamEvent::final_response_with_default_usage(),
            ],
            vec![
                MockStreamEvent::text("final"),
                MockStreamEvent::final_response_with_default_usage(),
            ],
        ];
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns(turns);
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 2, "both dispatches must be recorded");
        assert_eq!(records[1].status, IterationStatus::Success);
    }

    /// Blocker 2: without a working-context snapshot, the candidate is absent —
    /// token_delta must be `None` (not a fabricated 0) and prefix_stable must be
    /// Unavailable (not fabricated as a real comparison).
    #[tokio::test]
    async fn shadow_without_snapshot_is_unavailable() {
        let sink = Arc::new(CapturingShadowSink::default());
        let model = MockCompletionModel::from_stream_turns([vec![
            MockStreamEvent::text("hi"),
            MockStreamEvent::final_response_with_default_usage(),
        ]]);
        // shadow_on=true but context=None (no snapshot available).
        let (params, _tx) = shadow_run_params(sink.clone(), true);
        run_agent_with_model(model, params).await.expect("run");
        let records = sink.records.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].prefix_stable, PrefixStability::Unavailable);
        assert_eq!(records[0].token_delta, None);
        assert_eq!(records[0].token_estimate_shadow, None);
    }
}
