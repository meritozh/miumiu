//! LLM router with retry, circuit breaker, and fallback support.
//!
//! Two entry points:
//! - [`LlmRouterTrait::chat`] — single-shot completion (memory Dream/Lawyer).
//! - [`LlmRouterTrait::run_agent`] — the persisted multi-turn agent loop (chat),
//!   driven with the resolved provider model and shared run control.
//!
//! Resilience features:
//! - **Retry**: up to `MAX_RETRIES` attempts with exponential backoff for
//!   transient errors (network, rate limit, 5xx).
//! - **Circuit breaker**: after `CIRCUIT_BREAKER_THRESHOLD` consecutive
//!   failures on a (provider, task) pair, the circuit opens and subsequent
//!   calls immediately fail for `CIRCUIT_BREAKER_COOLDOWN_SECS` seconds.
//! - **Fallback**: if the route has a `fallback` config and the primary fails
//!   (or its circuit is open), try the fallback route instead.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::agent::types::AgentEvent;
use crate::llm::providers::agent_loop::{AgentLoopError, AgentRunOutput, AgentRunParams};
use crate::llm::providers::{builtin_adapters, LlmAdapterRegistration, LlmAdapterRegistry};
use crate::llm::registry::{Registry, RoutedModel};
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId, RouteConfig, TaskType};
use crate::runtime::graph::model::EffectClass;
use crate::tools::types::ToolOutcome;

/// Maximum retry attempts for transient errors (total attempts = 1 + MAX_RETRIES).
const MAX_RETRIES: u32 = 2;
/// Initial backoff in milliseconds for retry (doubles each attempt).
const RETRY_BASE_BACKOFF_MS: u64 = 500;
/// Consecutive failures before the circuit breaker opens.
const CIRCUIT_BREAKER_THRESHOLD: u32 = 5;
/// How long (seconds) an open circuit stays open before going half-open.
const CIRCUIT_BREAKER_COOLDOWN_SECS: u64 = 60;

// ── Circuit breaker ───────────────────────────────────────────────────

/// Circuit breaker state for one (provider, task_type) pair.
#[derive(Debug)]
struct CircuitState {
    consecutive_failures: AtomicU64,
    /// Unix timestamp (seconds) when the circuit opened. 0 = closed.
    opened_at: AtomicU64,
}

impl CircuitState {
    fn new() -> Self {
        Self {
            consecutive_failures: AtomicU64::new(0),
            opened_at: AtomicU64::new(0),
        }
    }

    /// Is the circuit currently open (failing fast)? Also handles the
    /// half-open transition: if the cooldown has elapsed, reset to closed.
    fn is_open(&self) -> bool {
        let opened = self.opened_at.load(Ordering::SeqCst);
        if opened == 0 {
            return false;
        }
        let now = now_secs();
        if now.saturating_sub(opened) >= CIRCUIT_BREAKER_COOLDOWN_SECS {
            // Cooldown passed: go half-open (reset failures, allow one probe).
            self.consecutive_failures.store(0, Ordering::SeqCst);
            self.opened_at.store(0, Ordering::SeqCst);
            false
        } else {
            true
        }
    }

    fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::SeqCst);
        self.opened_at.store(0, Ordering::SeqCst);
    }

    fn record_failure(&self) {
        let prev = self.consecutive_failures.fetch_add(1, Ordering::SeqCst);
        if prev + 1 >= CIRCUIT_BREAKER_THRESHOLD as u64 {
            self.opened_at.store(now_secs(), Ordering::SeqCst);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn circuit_key(provider: &str, task: TaskType) -> String {
    format!("{provider}:{task:?}")
}

// ── Router ────────────────────────────────────────────────────────────

pub struct LlmRouter {
    agent_loop: Arc<dyn miumiu_contracts::agent_loop::AgentLoop>,
    registry: Arc<Registry>,
    auth_configuration_id: uuid::Uuid,
    adapters: Arc<LlmAdapterRegistry>,
    _adapter_registrations: Vec<LlmAdapterRegistration>,
    /// Circuit breaker states keyed by "provider_id:task_type".
    circuits: Mutex<HashMap<String, Arc<CircuitState>>>,
}

impl LlmRouter {
    pub(crate) async fn suggest_harness(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<AssistantMessage> {
        let (route, key) = require_keyed_route(&self.registry, request.task_type)?;
        let adapter = self
            .adapters
            .get(route.provider.id)
            .ok_or_else(|| anyhow::anyhow!("no adapter for harness adviser"))?;
        adapter.chat(&route, &key, request).await
    }

    /// One admitted request, one provider attempt. A lost reply leaves usage
    /// unknown and cannot be retried through an unmetered fallback route.
    pub(crate) async fn work_chat(
        &self,
        lease: &crate::runtime::execution::ExecutionHandle,
        kind: crate::runtime::execution::ModelCallKind,
        id: String,
        request: ChatRequest,
    ) -> anyhow::Result<AssistantMessage> {
        let max = request
            .max_tokens
            .ok_or_else(|| anyhow::anyhow!("bounded work output required"))?;
        let (routed, key) = require_keyed_route(&self.registry, request.task_type)?;
        let adapter = self
            .adapters
            .get(routed.provider.id)
            .ok_or_else(|| anyhow::anyhow!("missing work model adapter"))?;
        let permit = lease
            .reserve_call(
                id,
                kind,
                serde_json::to_vec(&request)?.len() as u64,
                u64::from(max),
            )
            .await?;
        let response = tokio::select! {
            biased;
            reply=adapter.chat(&routed,&key,request)=>reply,
            stopped=lease.stopped_signal()=>Err(stopped.into()),
        };
        permit
            .settle(response.as_ref().ok().and_then(|r| r.usage.clone()))
            .await?;
        response
    }
    pub fn new(registry: Arc<Registry>) -> Self {
        let adapters = Arc::new(LlmAdapterRegistry::new());
        let registrations = builtin_adapters()
            .into_iter()
            .map(|adapter| adapters.register(adapter))
            .collect::<anyhow::Result<Vec<_>>>()
            .expect("built-in LLM adapters have unique provider ids");
        Self::with_adapters_and_registrations(
            registry,
            adapters,
            registrations,
            Arc::new(crate::llm::providers::agent_loop::BuiltinLoop),
        )
    }

    pub fn with_adapters(registry: Arc<Registry>, adapters: Arc<LlmAdapterRegistry>) -> Self {
        Self::with_agent_loop(
            registry,
            adapters,
            Arc::new(crate::llm::providers::agent_loop::BuiltinLoop),
        )
    }

    pub fn with_agent_loop(
        registry: Arc<Registry>,
        adapters: Arc<LlmAdapterRegistry>,
        agent_loop: Arc<dyn miumiu_contracts::agent_loop::AgentLoop>,
    ) -> Self {
        Self::with_adapters_and_registrations(registry, adapters, Vec::new(), agent_loop)
    }

    fn with_adapters_and_registrations(
        registry: Arc<Registry>,
        adapters: Arc<LlmAdapterRegistry>,
        registrations: Vec<LlmAdapterRegistration>,
        agent_loop: Arc<dyn miumiu_contracts::agent_loop::AgentLoop>,
    ) -> Self {
        let mut circuits = HashMap::new();
        for task in [
            TaskType::Chat,
            TaskType::MemoryDream,
            TaskType::MemoryLawyer,
            TaskType::General,
        ] {
            if let Ok(route) = registry.resolve_route(task) {
                let key = circuit_key(route.provider.id.as_route_name(), task);
                circuits.insert(key, Arc::new(CircuitState::new()));
                if let Some(fb) = route.route.fallback.as_ref() {
                    let fb_key = circuit_key(&fb.provider, task);
                    circuits
                        .entry(fb_key)
                        .or_insert_with(|| Arc::new(CircuitState::new()));
                }
            }
        }
        Self {
            registry,
            adapters,
            agent_loop,
            auth_configuration_id: uuid::Uuid::new_v4(),
            _adapter_registrations: registrations,
            circuits: Mutex::new(circuits),
        }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// The adapters mounted in this runtime, including custom bundles.
    pub fn has_provider(&self, provider: ProviderId) -> bool {
        self.adapters.contains(provider)
    }

    fn get_circuit(&self, provider: &str, task: TaskType) -> Arc<CircuitState> {
        let key = circuit_key(provider, task);
        let mut guard = self.circuits.lock().expect("circuit lock poisoned");
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(CircuitState::new()))
            .clone()
    }
}

// ── Transient error detection ─────────────────────────────────────────

pub(crate) fn is_transient_error(err: &anyhow::Error) -> bool {
    if err.is::<crate::llm::providers::agent_loop::NonReplayableAgentError>()
        || err.is::<AgentLoopError>()
    {
        return false;
    }
    let msg = err.to_string().to_lowercase();
    msg.contains("timeout")
        || msg.contains("timed out")
        || msg.contains("connection")
        || msg.contains("rate limit")
        || msg.contains("429")
        || msg.contains("500")
        || msg.contains("502")
        || msg.contains("503")
        || msg.contains("504")
        || msg.contains("unavailable")
        || msg.contains("eof")
        || msg.contains("reset by peer")
        || msg.contains("dns")
        || msg.contains("temporary failure")
}

struct AgentReplayGuard {
    events: broadcast::Receiver<AgentEvent>,
    pending_writes: HashSet<String>,
    replay_blocked: bool,
}

impl AgentReplayGuard {
    fn new(events: &broadcast::Sender<AgentEvent>) -> Self {
        Self {
            events: events.subscribe(),
            pending_writes: HashSet::new(),
            replay_blocked: false,
        }
    }

    fn allows_replay(&mut self) -> bool {
        loop {
            match self.events.try_recv() {
                Ok(AgentEvent::ToolStart {
                    tool_call_id,
                    effect_contract,
                    ..
                }) if matches!(
                    effect_contract.effect_class,
                    EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite
                ) =>
                {
                    self.pending_writes.insert(tool_call_id);
                }
                Ok(AgentEvent::ToolEnd {
                    tool_call_id,
                    outcome,
                    ..
                }) if self.pending_writes.remove(&tool_call_id) => {
                    if matches!(outcome, ToolOutcome::Succeeded | ToolOutcome::EffectUnknown) {
                        self.replay_blocked = true;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => break,
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    self.replay_blocked = true;
                }
            }
        }

        !self.replay_blocked && self.pending_writes.is_empty()
    }
}

// ── Public trait ──────────────────────────────────────────────────────

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput>;
}

// ── Route resolution helpers ──────────────────────────────────────────

fn require_keyed_route(
    registry: &Registry,
    task: TaskType,
) -> anyhow::Result<(RoutedModel, String)> {
    let routed = registry.resolve_route(task)?;
    let key = extract_api_key(&routed, task)?;
    Ok((routed, key))
}

fn resolve_fallback_route(
    registry: &Registry,
    route: &RouteConfig,
    task: TaskType,
) -> anyhow::Result<(RoutedModel, String)> {
    let pid = ProviderId::from_route_name(&route.provider).ok_or_else(|| {
        anyhow::anyhow!(
            "fallback route for {task:?} references unknown provider '{}'",
            route.provider
        )
    })?;
    let routed = registry.resolve_provider_model(pid, &route.model)?;
    let key = extract_api_key(&routed, task)?;
    Ok((routed, key))
}

fn extract_api_key(routed: &RoutedModel, task: TaskType) -> anyhow::Result<String> {
    if routed.provider.id.uses_subscription() {
        if routed.provider.is_authenticated() {
            return Ok(String::new());
        }
        return Err(anyhow::anyhow!(
            "provider {} is not logged in with ChatGPT for task {task:?} — run `codex login`",
            routed.provider.id,
        ));
    }
    Ok(routed
        .provider
        .api_key
        .as_ref()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "provider {} has no API key for task {task:?} — set providers.{}.apiKey \
                 in config or export {}",
                routed.provider.id,
                routed.provider.id.as_route_name(),
                routed
                    .provider
                    .id
                    .api_key_env_var()
                    .unwrap_or("the provider API key"),
            )
        })?
        .expose()
        .to_string())
}

// ── Trait implementation ──────────────────────────────────────────────

#[async_trait]
impl miumiu_contracts::model::ModelCompletion for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        let task = request.task_type;

        // Resolve primary route.
        let (routed, api_key) = match require_keyed_route(&self.registry, task) {
            Ok(v) => v,
            Err(e) => return Err(e),
        };
        let provider_name = routed.provider.id.as_route_name().to_string();
        let fallback_cfg = routed.route.fallback.clone();

        // Try primary with retry.
        let primary_result = retry_loop(
            task,
            &provider_name,
            self.get_circuit(&provider_name, task),
            || async {
                let adapter = self.adapters.get(routed.provider.id).ok_or_else(|| {
                    anyhow::anyhow!("no LLM adapter registered for {}", routed.provider.id)
                })?;
                adapter.chat(&routed, &api_key, request.clone()).await
            },
            || true,
        )
        .await;

        match primary_result {
            Ok(val) => Ok(val),
            Err(primary_err) => {
                // Try fallback if configured.
                let Some(fb) = fallback_cfg else {
                    return Err(primary_err);
                };
                tracing::warn!(
                    "primary chat route ({provider_name}) failed: {primary_err}, \
                     trying fallback {}:{}",
                    fb.provider,
                    fb.model
                );
                self.chat_fallback(task, &fb, request, primary_err).await
            }
        }
    }
}
#[async_trait]
impl LlmRouterTrait for LlmRouter {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage> {
        miumiu_contracts::model::ModelCompletion::chat(self, request).await
    }

    async fn run_agent(&self, mut params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
        loop {
            match self.run_current_route(clone_agent_params(&params)).await {
                Err(error) if error.is::<crate::llm::providers::agent_loop::RouteChanged>() => {
                    params.continuation =
                        Some(error.downcast::<crate::llm::providers::agent_loop::RouteChanged>()?);
                }
                other => return other,
            }
        }
    }
}

// A subscription adapter reads its locally managed credentials when binding a
// model. Detect replacement between steps without reading or fingerprinting
// token bytes, account identifiers, or private credential paths.
fn subscription_generation() -> Option<String> {
    let meta = std::fs::metadata(plugin_config::codex::auth_file_path()?).ok()?;
    let mut generation = blake3::Hasher::new();
    generation.update(&meta.len().to_le_bytes());
    generation.update(
        &meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos()
            .to_le_bytes(),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        generation.update(&meta.dev().to_le_bytes());
        generation.update(&meta.ino().to_le_bytes());
        generation.update(&meta.ctime().to_le_bytes());
        generation.update(&meta.ctime_nsec().to_le_bytes());
    }
    Some(generation.finalize().to_hex().to_string())
}

impl LlmRouter {
    fn bind_model(
        &self,
        task: TaskType,
        primary: Option<&RouteConfig>,
        route: &RoutedModel,
        generation: u64,
    ) -> crate::llm::providers::agent_loop::ModelBinding {
        let catalog = self.registry.clone();
        let adapters = self.adapters.clone();
        let provider = route.provider.id;
        let expected = primary.map(|primary| {
            (
                primary.provider.clone(),
                primary.model.clone(),
                primary.reasoning_effort,
            )
        });
        let subscription = provider.uses_subscription();
        let registry_generation = self.registry.generation();
        let auth_generation = if subscription {
            subscription_generation()
        } else {
            Some(format!("{}:{registry_generation}", self.auth_configuration_id))
        };
        let snapshot = serde_json::json!({
            "auth_source":if subscription {"codex_subscription"} else {"provider_config"},
            "provider_id":provider.as_route_name(),"model":route.route.model,"reasoning_effort":route.route.reasoning_effort,"adapter_generation":generation,
            "capabilities":route.model.info.capabilities,"model_limits":route.model.info.limit,
            "credential_generation": auth_generation,
        });
        crate::llm::providers::agent_loop::ModelBinding {
            snapshot,
            changed: Arc::new(move || {
                (subscription && subscription_generation() != auth_generation)
                    || (!subscription && catalog.generation() != registry_generation)
                    || expected.as_ref().is_some_and(|expected| {
                        catalog.resolve_route(task).map_or(true, |r| {
                            (&r.route.provider, &r.route.model, &r.route.reasoning_effort)
                                != (&expected.0, &expected.1, &expected.2)
                        })
                    })
                    || adapters
                        .get_versioned(provider)
                        .is_none_or(|(rev, _)| rev != generation)
            }),
        }
    }

    async fn run_current_route(
        &self,
        mut params: AgentRunParams,
    ) -> anyhow::Result<AgentRunOutput> {
        params.validate_execution()?;
        let task = if params.control.execution.is_some() {
            TaskType::General
        } else {
            TaskType::Chat
        };

        // Resolve primary route.
        let profile_model = params
            .context
            .as_ref()
            .and_then(|ctx| ctx.native_attempt())
            .and_then(|a| a.profile)
            .and_then(|p| p.model);
        let follow_session_route = profile_model.is_none();
        let (routed, api_key) = match profile_model {
            Some(binding) => resolve_fallback_route(&self.registry, &binding.route(), task)?,
            None => require_keyed_route(&self.registry, task)?,
        };
        let provider_name = routed.provider.id.as_route_name().to_string();
        let fallback_cfg = routed.route.fallback.clone();

        // Set model output limit for stop_reason detection.
        params.model_output_limit = routed.model.info.limit.output;
        params.model_context_limit = routed.model.info.limit.context;
        params.model_input_limit = routed.model.info.limit.input;
        let params = Arc::new(params);
        let mut replay_guard = AgentReplayGuard::new(&params.events);

        // Try primary with retry.
        let primary_result = retry_loop(
            task,
            &provider_name,
            self.get_circuit(&provider_name, task),
            || async {
                let mut p = clone_agent_params(&params);
                let (generation, adapter) = self
                    .adapters
                    .get_versioned(routed.provider.id)
                    .ok_or_else(|| {
                        anyhow::anyhow!("no LLM adapter registered for {}", routed.provider.id)
                    })?;
                p.binding = Some(self.bind_model(
                    task,
                    follow_session_route.then_some(&routed.route),
                    &routed,
                    generation,
                ));
                adapter
                    .run_agent(&routed, &api_key, p, self.agent_loop.as_ref())
                    .await
            },
            || {
                !params.replay_guard.load(Ordering::SeqCst)
                    && !params.aborted.load(Ordering::SeqCst)
                    && replay_guard.allows_replay()
            },
        )
        .await;

        match primary_result {
            Ok(val) => Ok(val),
            Err(primary_err)
                if primary_err.is::<crate::llm::providers::agent_loop::RouteChanged>() =>
            {
                Err(primary_err)
            }
            Err(primary_err) => {
                if params
                    .replay_guard
                    .load(std::sync::atomic::Ordering::SeqCst)
                    || params.aborted.load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(primary_err);
                }

                if primary_err.downcast_ref::<AgentLoopError>().is_some() {
                    return Err(primary_err);
                }
                if !replay_guard.allows_replay() {
                    return Err(anyhow::anyhow!(
                        "primary agent route failed after a tool side effect; \
                         refusing retry or fallback replay: {primary_err}"
                    ));
                }
                let Some(fb) = fallback_cfg else {
                    return Err(primary_err);
                };
                tracing::warn!(
                    "primary agent route ({provider_name}) failed: {primary_err}, \
                     trying fallback {}:{}",
                    fb.provider,
                    fb.model
                );
                self.agent_fallback(task, &fb, &params, primary_err).await
            }
        }
    }
}

// ── Fallback dispatchers ──────────────────────────────────────────────

impl LlmRouter {
    async fn chat_fallback(
        &self,
        task: TaskType,
        fb: &RouteConfig,
        request: ChatRequest,
        primary_err: anyhow::Error,
    ) -> anyhow::Result<AssistantMessage> {
        let (fb_routed, fb_key) = match resolve_fallback_route(&self.registry, fb, task) {
            Ok(v) => v,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "primary failed: {primary_err}; fallback resolution failed: {e}"
                ));
            }
        };
        let fb_provider = fb_routed.provider.id.as_route_name().to_string();
        let circuit = self.get_circuit(&fb_provider, task);

        if circuit.is_open() {
            return Err(anyhow::anyhow!(
                "primary failed: {primary_err}; fallback {fb_provider} circuit is open"
            ));
        }

        let adapter = self.adapters.get(fb_routed.provider.id).ok_or_else(|| {
            anyhow::anyhow!(
                "primary failed: {primary_err}; no LLM adapter registered for {}",
                fb_routed.provider.id
            )
        })?;
        match adapter.chat(&fb_routed, &fb_key, request).await {
            Ok(val) => {
                circuit.record_success();
                Ok(val)
            }
            Err(fb_err) => {
                circuit.record_failure();
                Err(anyhow::anyhow!(
                    "primary failed: {primary_err}; fallback failed: {fb_err}"
                ))
            }
        }
    }

    async fn agent_fallback(
        &self,
        task: TaskType,
        fb: &RouteConfig,
        params: &Arc<AgentRunParams>,
        primary_err: anyhow::Error,
    ) -> anyhow::Result<AgentRunOutput> {
        let (fb_routed, fb_key) = match resolve_fallback_route(&self.registry, fb, task) {
            Ok(v) => v,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "primary failed: {primary_err}; fallback resolution failed: {e}"
                ));
            }
        };
        let fb_provider = fb_routed.provider.id.as_route_name().to_string();
        let circuit = self.get_circuit(&fb_provider, task);

        if circuit.is_open() {
            return Err(anyhow::anyhow!(
                "primary failed: {primary_err}; fallback {fb_provider} circuit is open"
            ));
        }

        let mut p = clone_agent_params(params);
        p.model_output_limit = fb_routed.model.info.limit.output;
        p.model_context_limit = fb_routed.model.info.limit.context;
        p.model_input_limit = fb_routed.model.info.limit.input;
        let (generation, adapter) = self
            .adapters
            .get_versioned(fb_routed.provider.id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "primary failed: {primary_err}; no LLM adapter registered for {}",
                    fb_routed.provider.id
                )
            })?;
        let primary = self.registry.resolve_route(task)?;
        p.binding = Some(self.bind_model(task, Some(&primary.route), &fb_routed, generation));
        match adapter
            .run_agent(&fb_routed, &fb_key, p, self.agent_loop.as_ref())
            .await
        {
            Ok(val) => {
                circuit.record_success();
                Ok(val)
            }
            Err(error) if error.is::<crate::llm::providers::agent_loop::RouteChanged>() => {
                Err(error)
            }
            Err(fb_err) => {
                circuit.record_failure();
                Err(anyhow::anyhow!(
                    "primary failed: {primary_err}; fallback failed: {fb_err}"
                ))
            }
        }
    }
}

// ── Shared helpers ────────────────────────────────────────────────────

fn clone_agent_params(p: &AgentRunParams) -> AgentRunParams {
    AgentRunParams {
        continuation: p.continuation.clone(),
        binding: p.binding.clone(),
        system_prompt: p.system_prompt.clone(),
        history: p.history.clone(),
        prompt: p.prompt.clone(),
        canonical_prompt: p.canonical_prompt.clone(),
        registry: p.registry.clone(),
        control: p.control.clone(),
        max_context_messages: p.max_context_messages,
        max_context_tokens: p.max_context_tokens,
        aborted: p.aborted.clone(),
        events: p.events.clone(),
        model_output_limit: p.model_output_limit,
        feature_scope: p.feature_scope,
        feature_snapshot: p.feature_snapshot.clone(),
        run_context: p.run_context.clone(),
        context: p.context.clone(),
        replay_guard: p.replay_guard.clone(),
        model_context_limit: p.model_context_limit,
        model_input_limit: p.model_input_limit,
        explicit_context_budget: p.explicit_context_budget,
        additional_params: p.additional_params.clone(),
    }
}

/// Retry loop with circuit breaker integration. Calls `attempt_fn` up to
/// `1 + MAX_RETRIES` times with exponential backoff for transient errors.
async fn retry_loop<F, Fut, T, R>(
    task: TaskType,
    provider_name: &str,
    circuit: Arc<CircuitState>,
    attempt_fn: F,
    mut replay_allowed: R,
) -> anyhow::Result<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
    R: FnMut() -> bool,
{
    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 0..=MAX_RETRIES {
        if circuit.is_open() {
            tracing::error!("circuit open for {provider_name}:{task:?}, failing fast");
            return Err(last_error
                .unwrap_or_else(|| anyhow::anyhow!("circuit open for {provider_name}:{task:?}")));
        }

        if attempt > 0 {
            let backoff = RETRY_BASE_BACKOFF_MS * (1u64 << (attempt - 1));
            tracing::info!(
                "retrying {task:?} on {provider_name} attempt {attempt}/{} after {backoff}ms",
                MAX_RETRIES + 1
            );
            tokio::time::sleep(Duration::from_millis(backoff)).await;
        }

        match attempt_fn().await {
            Ok(val) => {
                circuit.record_success();
                return Ok(val);
            }
            Err(e) if e.is::<crate::llm::providers::agent_loop::RouteChanged>() => return Err(e),
            Err(e) => {
                circuit.record_failure();
                let transient = is_transient_error(&e);
                tracing::warn!(
                    "{task:?} attempt {attempt} on {provider_name} failed (transient={transient}): {e:#}"
                );
                if !transient {
                    return Err(e);
                }
                if !replay_allowed() {
                    return Err(e);
                }
                last_error = Some(e);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("all retry attempts failed")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::types::{MemoryExposureContract, ToolEffectContract};
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    fn send_tool_start(
        events: &broadcast::Sender<AgentEvent>,
        call_id: &str,
        effect_contract: ToolEffectContract,
    ) {
        let _ = events.send(AgentEvent::ToolStart {
            tool_name: "write".to_string(),
            tool_call_id: call_id.to_string(),
            arguments: json!({}),
            effect_contract,
            memory_exposure: MemoryExposureContract::none(),
        });
    }

    fn send_tool_end(events: &broadcast::Sender<AgentEvent>, call_id: &str, outcome: ToolOutcome) {
        let _ = events.send(AgentEvent::ToolEnd {
            tool_name: "write".to_string(),
            tool_call_id: call_id.to_string(),
            result: String::new(),
            success: outcome.is_success(),
            outcome,
            error: None,
        });
    }

    #[tokio::test]
    async fn agent_retry_stops_after_a_tool_side_effect() {
        let (events, _receiver) = broadcast::channel(16);
        let mut replay_guard = AgentReplayGuard::new(&events);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempt_counter = attempts.clone();

        let result = retry_loop(
            TaskType::Chat,
            "test",
            Arc::new(CircuitState::new()),
            || {
                let attempt = attempt_counter.fetch_add(1, Ordering::SeqCst);
                let events = events.clone();
                async move {
                    if attempt == 0 {
                        send_tool_start(
                            &events,
                            "write-1",
                            ToolEffectContract::non_idempotent_write(),
                        );
                        send_tool_end(&events, "write-1", ToolOutcome::Succeeded);
                        Err(anyhow::anyhow!("connection reset by peer"))
                    } else {
                        Ok(())
                    }
                }
            },
            || replay_guard.allows_replay(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!replay_guard.allows_replay());
    }

    #[test]
    fn rejected_write_does_not_block_replay_but_unknown_effect_does() {
        let (events, _receiver) = broadcast::channel(16);
        let mut replay_guard = AgentReplayGuard::new(&events);
        send_tool_start(&events, "rejected", ToolEffectContract::idempotent_write());
        send_tool_end(&events, "rejected", ToolOutcome::RejectedBeforeDispatch);
        assert!(replay_guard.allows_replay());

        send_tool_start(&events, "unknown", ToolEffectContract::idempotent_write());
        send_tool_end(&events, "unknown", ToolOutcome::EffectUnknown);
        assert!(!replay_guard.allows_replay());
    }
}
