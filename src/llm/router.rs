//! LLM router with retry, circuit breaker, and fallback support.
//!
//! Two entry points:
//! - [`LlmRouterTrait::chat`] — single-shot completion (topic routing, graph nodes).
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

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use miumiu_contracts::model::ModelRequest;

use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams, ControlledStop};
use crate::llm::providers::ConnectModel;
use crate::llm::registry::{Registry, RoutedModel};
use crate::llm::types::{AssistantMessage, ChatRequest, ProviderId, RouteConfig, TaskType};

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
    providers: HashMap<ProviderId, ConnectModel>,
    /// Circuit breaker states keyed by "provider_id:task_type".
    circuits: Mutex<HashMap<String, Arc<CircuitState>>>,
}

impl LlmRouter {
    pub(crate) async fn suggest_harness(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<AssistantMessage> {
        let (route, key) = require_keyed_route(&self.registry, request.task_type)?;
        let connect = self
            .providers
            .get(&route.provider.id)
            .ok_or_else(|| anyhow::anyhow!("no adapter for harness adviser"))?;
        complete_chat(connect, &route, &key, request).await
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
        let connect = self
            .providers
            .get(&routed.provider.id)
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
            reply=complete_chat(connect,&routed,&key,request)=>reply,
            stopped=lease.stopped_signal()=>Err(stopped.into()),
        };
        permit
            .settle(response.as_ref().ok().and_then(|r| r.usage.clone()))
            .await?;
        response
    }

    pub fn new(
        registry: Arc<Registry>,
        providers: impl IntoIterator<Item = (ProviderId, ConnectModel)>,
    ) -> Self {
        Self::with_agent_loop(
            registry,
            providers,
            Arc::new(crate::llm::providers::agent_loop::BuiltinLoop),
        )
    }

    pub fn with_agent_loop(
        registry: Arc<Registry>,
        providers: impl IntoIterator<Item = (ProviderId, ConnectModel)>,
        agent_loop: Arc<dyn miumiu_contracts::agent_loop::AgentLoop>,
    ) -> Self {
        Self {
            registry,
            providers: providers.into_iter().collect(),
            agent_loop,
            auth_configuration_id: uuid::Uuid::new_v4(),
            circuits: Mutex::new(HashMap::new()),
        }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Whether an agent turn routes through providers allowed to receive
    /// session content. The turn takes the route `run_current_route` does: the
    /// model its harness profile `pinned`, else its task's route, a governed
    /// execution's (Work) or chat's.
    pub(crate) fn agent_route_trusted(
        &self,
        governed: bool,
        pinned: Option<&miumiu_contracts::harness::ModelBinding>,
    ) -> bool {
        match pinned {
            Some(binding) => self.registry.chain_trusted(&binding.route()),
            None => self.registry.route_trusted(agent_task(governed)),
        }
    }

    /// Whether this runtime mounted the provider.
    pub fn has_provider(&self, provider: ProviderId) -> bool {
        self.providers.contains_key(&provider)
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

/// Retrying helps only when the provider itself failed transiently (transport, stream,
/// 408/409/429/5xx). Provider clients report every failure as a typed `ModelError`; a
/// controlled stop, a non-replayable agent error or any other error is never retried.
pub(crate) fn is_transient_error(err: &anyhow::Error) -> bool {
    if err.is::<crate::llm::providers::agent_loop::NonReplayableAgentError>()
        || err.is::<ControlledStop>()
    {
        return false;
    }
    err.chain()
        .find_map(|cause| cause.downcast_ref::<miumiu_contracts::model::ModelError>())
        .is_some_and(miumiu_contracts::model::ModelError::is_transient)
}

// ── Public trait ──────────────────────────────────────────────────────

#[async_trait]
pub trait LlmRouterTrait: Send + Sync {
    async fn chat(&self, request: ChatRequest) -> anyhow::Result<AssistantMessage>;
    async fn run_agent(&self, params: AgentRunParams) -> anyhow::Result<AgentRunOutput>;
}

/// The task an agent turn routes on: a governed execution (Work) on `General`,
/// everything else on `Chat`.
fn agent_task(governed: bool) -> TaskType {
    if governed {
        TaskType::General
    } else {
        TaskType::Chat
    }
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
    let mut routed = registry.resolve_provider_model(pid, &route.model)?;
    routed.route.reasoning_effort = route.reasoning_effort;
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
impl LlmRouterTrait for LlmRouter {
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
                let connect = self.providers.get(&routed.provider.id).ok_or_else(|| {
                    anyhow::anyhow!("no LLM adapter registered for {}", routed.provider.id)
                })?;
                complete_chat(connect, &routed, &api_key, request.clone()).await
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

    async fn run_agent(&self, mut params: AgentRunParams) -> anyhow::Result<AgentRunOutput> {
        loop {
            match self.run_current_route(params.clone()).await {
                Err(error) if error.is::<crate::llm::providers::agent_loop::RouteChanged>() => {
                    params.continuation =
                        Some(error.downcast::<crate::llm::providers::agent_loop::RouteChanged>()?);
                }
                other => return other,
            }
        }
    }
}

// A subscription provider reads its locally managed credentials when binding a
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
    ) -> crate::llm::providers::agent_loop::ModelBinding {
        let catalog = self.registry.clone();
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
            "provider_id":provider.as_route_name(),"model":route.route.model,"reasoning_effort":route.route.reasoning_effort,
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
            }),
        }
    }

    async fn run_current_route(
        &self,
        params: AgentRunParams,
    ) -> anyhow::Result<AgentRunOutput> {
        params.validate_execution()?;
        let task = agent_task(params.control.execution.is_some());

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

        let request_reasoning_effort = params.reasoning_effort;
        let params = Arc::new(params);

        // Try primary with retry.
        let primary_result = retry_loop(
            task,
            &provider_name,
            self.get_circuit(&provider_name, task),
            || async {
                let mut p = (*params).clone();
                apply_route(&mut p, &routed, request_reasoning_effort);
                let connect = self.providers.get(&routed.provider.id).ok_or_else(|| {
                    anyhow::anyhow!("no LLM adapter registered for {}", routed.provider.id)
                })?;
                p.binding = Some(self.bind_model(
                    task,
                    follow_session_route.then_some(&routed.route),
                    &routed,
                ));
                self.drive_agent(connect, &routed, &api_key, p).await
            },
            || {
                !params.replay_guard.load(Ordering::SeqCst)
                    && !params.aborted.load(Ordering::SeqCst)
            },
        )
        .await;

        match primary_result {
            Ok(val) => Ok(val),
            Err(primary_err)
                if primary_err.is::<crate::llm::providers::agent_loop::RouteChanged>()
                    || primary_err.is::<ControlledStop>()
                    || params.replay_guard.load(Ordering::SeqCst)
                    || params.aborted.load(Ordering::SeqCst) =>
            {
                Err(primary_err)
            }
            Err(primary_err) => {
                let Some(fb) = fallback_cfg else {
                    return Err(primary_err);
                };
                tracing::warn!(
                    "primary agent route ({provider_name}) failed: {primary_err}, \
                     trying fallback {}:{}",
                    fb.provider,
                    fb.model
                );
                self.agent_fallback(task, &fb, &params, request_reasoning_effort, primary_err)
                    .await
            }
        }
    }
}

// ── Fallback dispatchers ──────────────────────────────────────────────

fn apply_route(
    params: &mut AgentRunParams,
    routed: &RoutedModel,
    request_reasoning_effort: Option<miumiu_contracts::llm::ReasoningEffort>,
) {
    params.model_output_limit = routed.model.info.limit.output;
    params.model_context_limit = routed.model.info.limit.context;
    params.model_input_limit = routed.model.info.limit.input;
    params.model_id = routed.route.model.clone();
    params.supports_reasoning = routed.model.info.capabilities.reasoning;
    params.reasoning_effort = request_reasoning_effort.or(routed.route.reasoning_effort);
}

impl LlmRouter {
    async fn run_fallback<T, F, Fut>(
        &self,
        task: TaskType,
        fb: &RouteConfig,
        primary_err: anyhow::Error,
        exec: F,
    ) -> anyhow::Result<T>
    where
        F: FnOnce(RoutedModel, String, ConnectModel) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<T>>,
    {
        let (fb_routed, fb_key) = resolve_fallback_route(&self.registry, fb, task)
            .map_err(|e| anyhow::anyhow!("primary failed: {primary_err}; fallback resolution failed: {e}"))?;
        let fb_provider = fb_routed.provider.id.as_route_name();
        let circuit = self.get_circuit(fb_provider, task);
        anyhow::ensure!(
            !circuit.is_open(),
            "primary failed: {primary_err}; fallback {fb_provider} circuit is open"
        );
        let connect = self
            .providers
            .get(&fb_routed.provider.id)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "primary failed: {primary_err}; no LLM adapter registered for {}",
                    fb_routed.provider.id
                )
            })?;
        match exec(fb_routed, fb_key, connect).await {
            Ok(val) => {
                circuit.record_success();
                Ok(val)
            }
            Err(error) if error.is::<crate::llm::providers::agent_loop::RouteChanged>() => Err(error),
            Err(fb_err) => {
                if is_transient_error(&fb_err) {
                    circuit.record_failure();
                }
                Err(anyhow::anyhow!(
                    "primary failed: {primary_err}; fallback failed: {fb_err}"
                ))
            }
        }
    }

    async fn chat_fallback(
        &self,
        task: TaskType,
        fb: &RouteConfig,
        request: ChatRequest,
        primary_err: anyhow::Error,
    ) -> anyhow::Result<AssistantMessage> {
        self.run_fallback(task, fb, primary_err, |routed, key, connect| async move {
            complete_chat(&connect, &routed, &key, request).await
        })
        .await
    }

    async fn agent_fallback(
        &self,
        task: TaskType,
        fb: &RouteConfig,
        params: &Arc<AgentRunParams>,
        request_reasoning_effort: Option<miumiu_contracts::llm::ReasoningEffort>,
        primary_err: anyhow::Error,
    ) -> anyhow::Result<AgentRunOutput> {
        self.run_fallback(task, fb, primary_err, |fb_routed, fb_key, connect| async move {
            let mut p = (**params).clone();
            apply_route(&mut p, &fb_routed, request_reasoning_effort);
            let primary = self.registry.resolve_route(task)?;
            p.binding = Some(self.bind_model(task, Some(&primary.route), &fb_routed));
            self.drive_agent(&connect, &fb_routed, &fb_key, p).await
        })
        .await
    }
}

// ── One provider call ─────────────────────────────────────────────────

/// One completion on the route's provider, without retry or fallback.
async fn complete_chat(
    connect: &ConnectModel,
    routed: &RoutedModel,
    key: &str,
    request: ChatRequest,
) -> anyhow::Result<AssistantMessage> {
    let model = connect(routed, key)?;
    let model_request = ModelRequest::from_chat_request(&request, routed)?;
    Ok(model.complete(model_request).await?.into_assistant_message())
}

impl LlmRouter {
    /// One agent run on the route's provider, without retry or fallback. `params`
    /// already carry the route's model, limits and reasoning effort (`apply_route`).
    async fn drive_agent(
        &self,
        connect: &ConnectModel,
        routed: &RoutedModel,
        key: &str,
        params: AgentRunParams,
    ) -> anyhow::Result<AgentRunOutput> {
        use tracing::Instrument;
        let span = model_run_span(
            routed.provider.id.as_route_name(),
            &routed.route.model,
            params.run_context.as_ref().map(|r| r.run_id.as_str()),
            params.run_context.as_ref().map(|r| r.session_id.as_str()),
        );
        let model = connect(routed, key)?;
        crate::llm::providers::agent_loop::run_with_driver(model, params, self.agent_loop.as_ref())
            .instrument(span)
            .await
    }
}

fn model_run_span(
    provider_id: &str,
    model_id: &str,
    run_id: Option<&str>,
    session_id: Option<&str>,
) -> tracing::Span {
    tracing::info_span!("model.run", provider_id, model_id, run_id, session_id)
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
            let backoff = last_error
                .as_ref()
                .and_then(|e| e.downcast_ref::<miumiu_contracts::model::ModelError>())
                .and_then(miumiu_contracts::model::ModelError::retry_after_ms)
                .map(|ms| ms.min(10_000))
                .unwrap_or_else(|| RETRY_BASE_BACKOFF_MS * (1u64 << (attempt - 1)));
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
                // Only a transient provider failure says the provider is unhealthy; a user
                // cancel, a budget stop, a 400 or a tool error must not open the circuit.
                let transient = is_transient_error(&e);
                if transient {
                    circuit.record_failure();
                }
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
    use crate::features::{FeatureScopeId, FeatureSnapshot};
    use crate::llm::providers::agent_loop::AgentRunControl;
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::llm::types::{AgentRunBudget, ChatMessage, LlmConfig, ModelInfo, ReasoningEffort};
    use crate::tools::registry::ToolRegistry;
    use miumiu_contracts::model::{ModelClient, ModelError, ModelMessage, ModelResponse, ModelStream};
    use serde_json::json;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::broadcast;

    #[test]
    fn only_transient_provider_failures_retry_or_count_against_the_circuit() {
        let http = |status| anyhow::Error::from(ModelError::Http { status, message: "x".into(), retry_after_ms: None });
        assert!(is_transient_error(&http(503)));
        assert!(is_transient_error(&http(429).context("calling the model")));
        assert!(is_transient_error(&ModelError::Stream("no stream data for 300s".into()).into()));
        assert!(!is_transient_error(&http(400)));
        assert!(!is_transient_error(&ControlledStop::Cancelled.into()));
        // Tool and runtime errors are not provider health, however they are worded.
        assert!(!is_transient_error(&anyhow::anyhow!("tool failed: connection refused (503)")));

        let circuit = CircuitState::new();
        for _ in 0..CIRCUIT_BREAKER_THRESHOLD {
            assert!(!circuit.is_open());
            circuit.record_failure();
        }
        assert!(circuit.is_open());
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedEffort {
        effective: Option<ReasoningEffort>,
        route: Option<ReasoningEffort>,
    }

    /// Records the effort each request carries next to the effort of the route it
    /// was connected for; a failing model rejects every request.
    struct RecordingModel {
        route: Option<ReasoningEffort>,
        fail: bool,
        recorded: Arc<Mutex<Vec<RecordedEffort>>>,
    }

    impl RecordingModel {
        fn provider(fail: bool, recorded: Arc<Mutex<Vec<RecordedEffort>>>) -> ConnectModel {
            Arc::new(move |routed: &RoutedModel, _: &str| {
                Ok(Arc::new(RecordingModel {
                    route: routed.route.reasoning_effort,
                    fail,
                    recorded: recorded.clone(),
                }) as Arc<dyn ModelClient>)
            })
        }

        fn record(&self, request: &ModelRequest) -> Result<MockModel, ModelError> {
            self.recorded.lock().unwrap().push(RecordedEffort {
                effective: request.reasoning_effort,
                route: self.route,
            });
            if self.fail {
                return Err(ModelError::InvalidRequest("primary failed".into()));
            }
            Ok(MockModel::from_stream_turns([vec![
                MockStreamEvent::text("ok"),
                MockStreamEvent::final_response_with_default_usage(),
            ]]))
        }
    }

    #[async_trait]
    impl ModelClient for RecordingModel {
        fn model_id(&self) -> &str {
            "recording-model"
        }

        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
            self.record(&request)?.complete(request).await
        }

        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
            self.record(&request)?.stream(request).await
        }
    }

    fn router_with_routes(
        primary_effort: Option<ReasoningEffort>,
        fallback_effort: Option<ReasoningEffort>,
    ) -> (
        LlmRouter,
        Arc<Mutex<Vec<RecordedEffort>>>,
        Arc<Mutex<Vec<RecordedEffort>>>,
    ) {
        let catalog: Vec<ModelInfo> = serde_json::from_value(json!([
            {
                "id": "claude-sonnet-4-5",
                "provider": "anthropic",
                "name": "Claude Sonnet",
                "limit": { "context": 200_000, "output": 8_192 },
                "capabilities": {
                    "tools": true,
                    "reasoning": true,
                    "attachment": false,
                    "modalities": { "input": ["text"], "output": ["text"] }
                }
            },
            {
                "id": "gpt-5",
                "provider": "openai",
                "name": "GPT-5",
                "limit": { "context": 200_000, "output": 8_192 },
                "capabilities": {
                    "tools": true,
                    "reasoning": true,
                    "attachment": false,
                    "modalities": { "input": ["text"], "output": ["text"] }
                }
            }
        ]))
        .unwrap();
        let config: LlmConfig = serde_json::from_value(json!({
            "providers": {
                "anthropic": { "apiKey": "k-anthropic" },
                "openai": { "apiKey": "k-openai" }
            },
            "routing": {
                "chat": {
                    "provider": "anthropic",
                    "model": "claude-sonnet-4-5",
                    "reasoningEffort": primary_effort,
                    "fallback": {
                        "provider": "openai",
                        "model": "gpt-5",
                        "reasoningEffort": fallback_effort
                    }
                }
            }
        }))
        .unwrap();
        let registry = Arc::new(Registry::build(catalog, &config).unwrap());
        let primary_calls = Arc::new(Mutex::new(Vec::new()));
        let fallback_calls = Arc::new(Mutex::new(Vec::new()));
        let router = LlmRouter::new(
            registry,
            [
                (
                    ProviderId::Anthropic,
                    RecordingModel::provider(true, primary_calls.clone()),
                ),
                (
                    ProviderId::OpenAi,
                    RecordingModel::provider(false, fallback_calls.clone()),
                ),
            ],
        );
        (router, primary_calls, fallback_calls)
    }

    fn agent_params(reasoning_effort: Option<ReasoningEffort>) -> AgentRunParams {
        let (events, _) = broadcast::channel(8);
        AgentRunParams {
            binding: None,
            continuation: None,
            system_prompt: None,
            history: Vec::new(),
            prompt: ModelMessage::user("hi"),
            canonical_prompt: ModelMessage::user("hi"),
            registry: Arc::new(ToolRegistry::new()),
            control: Arc::new(AgentRunControl::new(AgentRunBudget::default())),
            max_context_messages: 20,
            aborted: Arc::new(AtomicBool::new(false)),
            events,
            model_output_limit: 0,
            feature_scope: FeatureScopeId::GLOBAL,
            feature_snapshot: Arc::new(FeatureSnapshot::default()),
            run_context: None,
            context: None,
            replay_guard: Arc::new(AtomicBool::new(false)),
            model_context_limit: 0,
            model_input_limit: None,
            model_id: String::new(),
            reasoning_effort,
            supports_reasoning: false,
        }
    }

    #[tokio::test]
    async fn agent_fallback_preserves_route_and_request_reasoning_effort() {
        let (router, primary, fallback) =
            router_with_routes(Some(ReasoningEffort::High), Some(ReasoningEffort::Low));
        router.run_agent(agent_params(None)).await.unwrap();
        assert_eq!(
            *primary.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::High),
                route: Some(ReasoningEffort::High),
            }]
        );
        assert_eq!(
            *fallback.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::Low),
                route: Some(ReasoningEffort::Low),
            }]
        );

        let (router, primary, fallback) = router_with_routes(Some(ReasoningEffort::High), None);
        router.run_agent(agent_params(None)).await.unwrap();
        assert_eq!(
            *primary.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::High),
                route: Some(ReasoningEffort::High),
            }]
        );
        assert_eq!(
            *fallback.lock().unwrap(),
            vec![RecordedEffort {
                effective: None,
                route: None,
            }]
        );

        let (router, primary, fallback) =
            router_with_routes(Some(ReasoningEffort::High), Some(ReasoningEffort::Low));
        router
            .run_agent(agent_params(Some(ReasoningEffort::Medium)))
            .await
            .unwrap();
        assert_eq!(
            *primary.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::Medium),
                route: Some(ReasoningEffort::High),
            }]
        );
        assert_eq!(
            *fallback.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::Medium),
                route: Some(ReasoningEffort::Low),
            }]
        );
    }

    #[tokio::test]
    async fn chat_fallback_preserves_fallback_route_reasoning_effort() {
        let (router, primary, fallback) =
            router_with_routes(Some(ReasoningEffort::High), Some(ReasoningEffort::Low));
        let req = ChatRequest {
            messages: vec![ChatMessage::User("hi".into())],
            task_type: TaskType::Chat,
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            tools: Vec::new(),
            reasoning_effort: None,
        };
        router.chat(req).await.unwrap();
        assert_eq!(
            *primary.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::High),
                route: Some(ReasoningEffort::High),
            }]
        );
        assert_eq!(
            *fallback.lock().unwrap(),
            vec![RecordedEffort {
                effective: Some(ReasoningEffort::Low),
                route: Some(ReasoningEffort::Low),
            }]
        );
    }
}
