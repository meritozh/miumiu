//! Bridge between `ToolRegistry` and rig's `ToolDyn` trait.
//!
//! `MiumiuTool` wraps one `Tool` from the registry, delegating execution to
//! an immutable feature-scoped tool snapshot. Each
//! shim carries the definition of the single tool it represents and emits
//! `AgentEvent::ToolStart`/`ToolEnd` around the call.
//!
//! Transient failures from retry-safe tools use bounded exponential backoff
//! (see `MAX_RETRIES` and `retry_delay`). Non-idempotent writes and permanent
//! failures (schema errors, permission denied, explicit tool errors) are
//! returned immediately.

use std::sync::Arc;
use std::time::Duration;

use rig_core::completion::ToolDefinition;
use rig_core::tool::{ToolDyn, ToolError};
use rig_core::wasm_compat::WasmBoxedFuture;
use tokio::sync::broadcast;

use crate::agent::types::{AgentEvent, AgentTool};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::runtime::run::RunContext;

/// Maximum characters in a serialized tool result before it is truncated.
/// Prevents oversized tool output (e.g. grep over a large codebase) from
/// exhausting the model's context window on the next turn.
const MAX_TOOL_OUTPUT_CHARS: usize = 50_000;
use crate::tools::registry::{ToolRegistry, ToolSetSnapshot};
use crate::tools::types::{
    GraphToolInvocationContext, MemoryExposureContract, Tool, ToolEffectContract,
    ToolInvocationContext, ToolOutcome,
};

/// Maximum number of retry attempts for transient tool failures.
const MAX_RETRIES: u32 = 2;

/// Base delay for exponential backoff (doubles each retry).
const RETRY_BASE_DELAY_MS: u64 = 500;

/// Compute the delay before the next retry attempt.
fn retry_delay(attempt: u32) -> Duration {
    let ms = RETRY_BASE_DELAY_MS * (1u64 << attempt.min(10));
    Duration::from_millis(ms)
}

fn max_internal_retries(effect: ToolEffectContract) -> u32 {
    if effect.is_automatic_retry_safe() {
        MAX_RETRIES
    } else {
        0
    }
}

/// Validate tool arguments against the tool's JSON Schema definition.
fn validate_tool_arguments(
    tool_name: &str,
    schema: &serde_json::Value,
    args: &serde_json::Value,
) -> Result<(), String> {
    let has_structure = schema.get("properties").is_some()
        || schema.get("type").is_some()
        || schema.get("required").is_some();
    if !has_structure {
        return Ok(());
    }

    let compiled = jsonschema::Validator::new(schema)
        .map_err(|e| format!("tool '{tool_name}' has invalid input schema: {e}"))?;

    match compiled.validate(args) {
        Ok(()) => Ok(()),
        Err(error) => Err(format!(
            "tool '{tool_name}' arguments failed schema validation: {error}"
        )),
    }
}

/// One rig tool backed by `ToolSetSnapshot::execute`.
pub struct MiumiuTool {
    abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    snapshot: ToolSetSnapshot,
    name: String,
    description: String,
    parameters: serde_json::Value,
    effect: ToolEffectContract,
    memory_exposure: MemoryExposureContract,
    run_context: Option<RunContext>,
    graph_context: Option<GraphToolInvocationContext>,
    events: Option<broadcast::Sender<AgentEvent>>,
    context: Option<Arc<crate::runtime::context::ContextTurn>>,
    call_id: Option<String>,
    result_gate: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

impl MiumiuTool {
    pub fn new(snapshot: ToolSetSnapshot, tool: &Tool) -> Self {
        Self {
            snapshot,
            abort: None,
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
            effect: tool.effect,
            memory_exposure: tool.memory_exposure.clone(),
            run_context: None,
            graph_context: None,
            events: None,
            context: None,
            call_id: None,
            result_gate: Default::default(),
        }
    }

    /// Attach an event sender so ToolStart/ToolEnd are emitted around execution.
    pub fn with_events(mut self, events: broadcast::Sender<AgentEvent>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_context(mut self, context: Arc<crate::runtime::context::ContextTurn>) -> Self {
        self.context = Some(context);
        self
    }

    pub(crate) fn with_abort(mut self, abort: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.abort = Some(abort);
        self
    }

    pub fn with_call_id(mut self, id: String) -> Self {
        self.call_id = Some(id);
        self
    }

    pub(crate) fn with_result_gate(
        mut self,
        prior: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Self {
        self.result_gate = tokio::sync::Mutex::new(prior);
        self
    }

    async fn emit(&self, event: AgentEvent) -> anyhow::Result<Option<mmdb::context::RecordPin>> {
        self.emit_with_sources(event, Vec::new()).await
    }

    async fn emit_with_sources(
        &self,
        event: AgentEvent,
        sources: Vec<mmdb::context::RecordPin>,
    ) -> anyhow::Result<Option<mmdb::context::RecordPin>> {
        if matches!(&event, AgentEvent::ToolEnd { .. }) {
            if let Some(prior) = self.result_gate.lock().await.take() {
                let _ = prior.await;
            }
        }
        let source = if let Some(context) = &self.context {
            Some(
                context
                    .emit_receipt_with_sources(event.clone(), sources)
                    .await?,
            )
        } else {
            None
        };
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
        Ok(source)
    }

    /// Associate this tool instance with a durable run and extension lineage.
    pub fn with_run_context(mut self, run_context: RunContext) -> Self {
        self.run_context = Some(run_context);
        self
    }

    /// Associate this shim with one durable graph node attempt. The stable
    /// idempotency key is forwarded to the handler and used as the tool-call
    /// identity instead of generating a random UUID.
    pub fn with_graph_context(mut self, graph_context: GraphToolInvocationContext) -> Self {
        self.graph_context = Some(graph_context);
        self
    }

    pub fn to_agent_tool(&self) -> AgentTool {
        AgentTool {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters_schema: self.parameters.clone(),
        }
    }
}

impl ToolDyn for MiumiuTool {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn definition<'a>(&'a self, _prompt: String) -> WasmBoxedFuture<'a, ToolDefinition> {
        let def = ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        };
        Box::pin(async move { def })
    }

    fn call<'a>(&'a self, args: String) -> WasmBoxedFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let name = self.name.clone();
            let run_context = self.run_context.clone();
            let graph_context = self.graph_context.clone();
            let run_id = run_context.as_ref().map(|run| run.run_id.clone());
            let id = graph_context
                .as_ref()
                .map(|graph| graph.node_execution_id.clone())
                .or_else(|| self.call_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            let parsed = serde_json::from_str::<serde_json::Value>(&args);
            let start_args = parsed
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| serde_json::Value::String(args.clone()));

            tracing::debug!(
                tool_name = %name,
                tool_call_id = %id,
                run_id = ?run_id,
                "tool call started"
            );

            self.emit(AgentEvent::ToolStart {
                tool_name: name.clone(),
                tool_call_id: id.clone(),
                arguments: start_args,
                effect_contract: self.effect,
                memory_exposure: self.memory_exposure.clone(),
            })
            .await
            .map_err(|error| ToolError::ToolCallError(error.into()))?;

            let value = match parsed {
                Ok(value) => value,
                Err(error) => {
                    let message = format!("invalid arguments JSON: {error}");
                    let result = format_tool_error(&name, &message, 0);
                    self.emit(AgentEvent::ToolEnd {
                        tool_name: name,
                        tool_call_id: id,
                        result: result.clone(),
                        success: false,
                        outcome: ToolOutcome::RejectedBeforeDispatch,
                        error: Some(message),
                    })
                    .await
                    .map_err(|error| ToolError::ToolCallError(error.into()))?;
                    return Ok(result);
                }
            };

            if let Err(error) = validate_tool_arguments(&name, &self.parameters, &value) {
                let message = error.clone();
                let result = format_tool_error(&name, &message, 0);
                self.emit(AgentEvent::ToolEnd {
                    tool_name: name,
                    tool_call_id: id,
                    result: result.clone(),
                    success: false,
                    outcome: ToolOutcome::RejectedBeforeDispatch,
                    error: Some(error),
                })
                .await
                .map_err(|error| ToolError::ToolCallError(error.into()))?;
                return Ok(result);
            }

            let mut ctx = ToolInvocationContext::from_snapshot(
                self.snapshot.scope(),
                self.snapshot.feature_digest(),
            )
            .with_execution(self.snapshot.execution().cloned())
            .with_invocation_id(id.clone());
            ctx.attempt_abort = self.abort.clone();
            ctx.user_turn = self.context.as_ref().and_then(|c| c.user_turn()).cloned();
            if let Some(run_context) = run_context {
                ctx = ctx.with_run(run_context);
            }
            if let Some(graph_context) = graph_context {
                ctx = ctx.with_graph(graph_context);
            }

            let native = self.context.as_ref().and_then(|c| c.native_attempt());
            let effectful = !matches!(
                self.effect.effect_class,
                crate::runtime::graph::model::EffectClass::Pure
                    | crate::runtime::graph::model::EffectClass::ReadOnly
            );
            let mut prepared = None;
            if let (Some(attempt), Some(context)) = (&native, &self.context) {
                let admission = if effectful {
                    match self.snapshot.get(&name) {
                        Some(tool) => attempt.before_effect(context, &id, &tool, &value).await,
                        None => Err(anyhow::anyhow!("tool absent from frozen schema")),
                    }
                } else {
                    attempt.before_read(context).await.map(|()| None)
                };
                match admission {
                    Ok(handler) => prepared = handler,
                    Err(error) => {
                        let diagnostic = format_tool_error(&name, &error.to_string(), 0);
                        self.emit(AgentEvent::ToolEnd {
                            tool_name: name,
                            tool_call_id: id,
                            result: diagnostic.clone(),
                            success: false,
                            outcome: ToolOutcome::RejectedBeforeDispatch,
                            error: Some(error.to_string()),
                        })
                        .await
                        .map_err(|e| ToolError::ToolCallError(e.into()))?;
                        return Ok(diagnostic);
                    }
                }
            }
            let mut last_error: Option<String> = None;
            // A released effect owns a single dispatch. A new invocation
            // requires fresh authority and reconciliation of the first action.
            let max_retries = if effectful && native.is_some() {
                0
            } else {
                max_internal_retries(self.effect)
            };
            for attempt in 0..=max_retries {
                if attempt > 0 {
                    let delay = retry_delay(attempt);
                    tracing::debug!(
                        "retrying tool '{name}' (attempt {}/{}) after {:.1}s",
                        attempt,
                        max_retries,
                        delay.as_secs_f64()
                    );
                    tokio::time::sleep(delay).await;
                    if let (Some(native), Some(context)) = (&native, &self.context) {
                        if let Err(error) = native.before_read(context).await {
                            let result = format_tool_error(&name, &error.to_string(), attempt);
                            self.emit(AgentEvent::ToolEnd {
                                tool_name: name,
                                tool_call_id: id,
                                result: result.clone(),
                                success: false,
                                outcome: ToolOutcome::FailedNoEffect,
                                error: Some(error.to_string()),
                            })
                            .await
                            .map_err(|e| ToolError::ToolCallError(e.into()))?;
                            return Ok(result);
                        }
                    }
                }

                match self
                    .snapshot
                    .execute_prepared(&name, &value, &ctx, prepared.as_ref())
                    .await
                {
                    Ok(tool_result) if tool_result.success => {
                        let raw_result = match &tool_result.output {
                            serde_json::Value::String(s) => s.clone(),
                            other => {
                                serde_json::to_string(other).unwrap_or_else(|_| other.to_string())
                            }
                        };

                        // Truncate oversized results to protect the model's
                        // context window. Append a note so the model knows
                        // the output was cut.
                        let result = if self.context.is_none()
                            && raw_result.chars().count() > MAX_TOOL_OUTPUT_CHARS
                        {
                            let truncated: String =
                                raw_result.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
                            let total = raw_result.chars().count();
                            tracing::warn!(
                                tool_name = %name,
                                total_chars = total,
                                limit = MAX_TOOL_OUTPUT_CHARS,
                                "tool result truncated"
                            );
                            format!(
                                "{truncated}\n\n... [truncated: {total} chars total, showing first {MAX_TOOL_OUTPUT_CHARS}]"
                            )
                        } else {
                            raw_result.clone()
                        };

                        tracing::debug!(
                            tool_name = %name,
                            tool_call_id = %id,
                            run_id = ?run_id,
                            "tool call succeeded"
                        );
                        let source = self
                            .emit_with_sources(
                                AgentEvent::ToolEnd {
                                    tool_name: name,
                                    tool_call_id: id.clone(),
                                    result: raw_result,
                                    success: true,
                                    outcome: tool_result.outcome,
                                    error: None,
                                },
                                tool_result.context_sources,
                            )
                            .await
                            .map_err(|error| ToolError::ToolCallError(error.into()))?;
                        if let Some(attempt) = native.as_ref().filter(|_| effectful) {
                            attempt
                                .receipt(&id, tool_result.outcome, source.clone())
                                .map_err(|e| ToolError::ToolCallError(e.into()))?;
                        }
                        if self.context.is_some() {
                            return Ok(serde_json::json!({
                                "result": serde_json::from_str::<serde_json::Value>(&result).unwrap_or(serde_json::Value::String(result)),
                                "source": source,
                            }).to_string());
                        }
                        return Ok(result);
                    }
                    Ok(tool_result) => {
                        let message = tool_result.error.unwrap_or_else(|| "tool failed".into());
                        let result = format_tool_error(&name, &message, 0);
                        let source = self
                            .emit(AgentEvent::ToolEnd {
                                tool_name: name,
                                tool_call_id: id.clone(),
                                result: serde_json::to_string(&tool_result.output)
                                    .unwrap_or_else(|_| result.clone()),
                                success: false,
                                outcome: tool_result.outcome,
                                error: Some(message),
                            })
                            .await
                            .map_err(|error| ToolError::ToolCallError(error.into()))?;
                        if let Some(attempt) = native.as_ref().filter(|_| effectful) {
                            attempt
                                .receipt(&id, tool_result.outcome, source.clone())
                                .map_err(|e| ToolError::ToolCallError(e.into()))?;
                        }
                        return Ok(result);
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let is_permanent = is_permanent_tool_error(&message);
                        tracing::warn!(
                            tool_name = %name,
                            tool_call_id = %id,
                            run_id = ?run_id,
                            attempt = attempt,
                            permanent = is_permanent,
                            effect_class = ?self.effect.effect_class,
                            "tool call error: {message}"
                        );
                        if is_permanent || attempt == max_retries {
                            let result = format_tool_error(&name, &message, attempt);
                            let outcome = ToolOutcome::dispatched_failure(self.effect);
                            let source = self
                                .emit(AgentEvent::ToolEnd {
                                    tool_name: name,
                                    tool_call_id: id.clone(),
                                    result: result.clone(),
                                    success: false,
                                    outcome,
                                    error: Some(message),
                                })
                                .await
                                .map_err(|error| ToolError::ToolCallError(error.into()))?;
                            if let Some(attempt) = native.as_ref().filter(|_| effectful) {
                                attempt
                                    .receipt(&id, outcome, source)
                                    .map_err(|e| ToolError::ToolCallError(e.into()))?;
                            }
                            return Ok(result);
                        }
                        last_error = Some(message);
                    }
                }
            }

            let msg = last_error.unwrap_or_else(|| "tool failed".into());
            Ok(format_tool_error(&name, &msg, 0))
        })
    }
}

fn is_permanent_tool_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("permission denied")
        || lower.contains("not found")
        || lower.contains("no such file")
        || lower.contains("invalid argument")
        || lower.contains("schema validation")
        || lower.contains("unsupported")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
}

fn categorize_tool_error(message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if lower.contains("permission denied")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
    {
        "permission"
    } else if lower.contains("not found") || lower.contains("no such file") {
        "not_found"
    } else if lower.contains("invalid argument")
        || lower.contains("schema validation")
        || lower.contains("invalid arguments")
    {
        "invalid_args"
    } else if lower.contains("timeout") || lower.contains("timed out") {
        "timeout"
    } else if lower.contains("network") || lower.contains("connection") {
        "network"
    } else {
        "execution"
    }
}

fn error_suggestion(category: &str) -> Option<&'static str> {
    match category {
        "permission" => Some("Request permission from the user or try a different approach."),
        "not_found" => Some("Check the path exists or try a different location."),
        "invalid_args" => Some("Fix the arguments and try again."),
        "timeout" => Some("The operation timed out. Try again with a smaller scope."),
        "network" => Some("Network issue. Check connectivity and retry."),
        _ => None,
    }
}

fn format_tool_error(tool_name: &str, message: &str, retries: u32) -> String {
    let category = categorize_tool_error(message);
    let suggestion = error_suggestion(category);

    let mut obj = serde_json::json!({
        "error": true,
        "tool": tool_name,
        "category": category,
        "message": message,
    });

    if let Some(sug) = suggestion {
        obj["suggestion"] = serde_json::Value::String(sug.to_string());
    }
    if retries > 0 {
        obj["retries"] = serde_json::Value::Number(retries.into());
    }

    serde_json::to_string(&obj).unwrap_or_else(|_| format!("Error: {message}"))
}

/// Build the full set of rig tools from one feature scope.
pub fn build_tool_set(
    registry: Arc<ToolRegistry>,
    feature_scope: FeatureScopeId,
    features: &FeatureSnapshot,
    run_context: Option<RunContext>,
    events: Option<broadcast::Sender<AgentEvent>>,
) -> Vec<Box<dyn ToolDyn>> {
    let snapshot = registry.snapshot(feature_scope, features);
    build_tool_set_from_snapshot(snapshot, run_context, None, events)
}

/// Build rig tools for a durable graph-node attempt.
///
pub fn build_tool_set_with_graph_context(
    registry: Arc<ToolRegistry>,
    feature_scope: FeatureScopeId,
    features: &FeatureSnapshot,
    run_context: Option<RunContext>,
    graph_context: Option<GraphToolInvocationContext>,
    events: Option<broadcast::Sender<AgentEvent>>,
) -> Vec<Box<dyn ToolDyn>> {
    let snapshot = registry.snapshot(feature_scope, features);
    build_tool_set_from_snapshot(snapshot, run_context, graph_context, events)
}

pub fn build_tool_set_from_snapshot(
    snapshot: ToolSetSnapshot,
    run_context: Option<RunContext>,
    graph_context: Option<GraphToolInvocationContext>,
    events: Option<broadcast::Sender<AgentEvent>>,
) -> Vec<Box<dyn ToolDyn>> {
    snapshot
        .list_tools()
        .into_iter()
        .map(|tool| {
            let mut rig_tool = MiumiuTool::new(snapshot.clone(), &tool);
            if let Some(ref context) = run_context {
                rig_tool = rig_tool.with_run_context(context.clone());
            }
            if let Some(ref context) = graph_context {
                rig_tool = rig_tool.with_graph_context(context.clone());
            }
            if let Some(ref tx) = events {
                rig_tool = rig_tool.with_events(tx.clone());
            }
            Box::new(rig_tool) as Box<dyn ToolDyn>
        })
        .collect()
}

/// Build tool definitions for display/inspection (without event wiring).
pub fn list_tool_definitions(
    registry: Arc<ToolRegistry>,
    feature_scope: FeatureScopeId,
    features: &FeatureSnapshot,
) -> Vec<AgentTool> {
    let snapshot = registry.snapshot(feature_scope, features);
    snapshot
        .list_tools()
        .into_iter()
        .map(|tool| MiumiuTool::new(snapshot.clone(), &tool).to_agent_tool())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{FeatureId, FeatureSnapshot, WORKSPACE_READ, WORKSPACE_WRITE};
    use crate::tools::registry::ToolRegistry;
    use crate::tools::types::ToolHandler;
    use std::sync::Mutex as StdMutex;

    struct EchoHandler;

    #[async_trait::async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(
            &self,
            input: &serde_json::Value,
            _context: &ToolInvocationContext,
        ) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({ "echoed": input }))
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
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::json_pointers(
                        vec!["/x".into()],
                        vec!["/echoed/x".into()],
                        vec![],
                        256,
                    )
                    .unwrap(),
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        registry
    }

    #[tokio::test]
    async fn build_tool_set_creates_one_tool_per_interface() {
        let registry = build_registry();
        let tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            None,
        );
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "echo");
    }

    #[tokio::test]
    async fn call_round_trips_and_emits_events() {
        let registry = build_registry();
        let (tx, mut rx) = broadcast::channel(16);
        let tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            Some(tx),
        );
        let out = tools[0].call(r#"{"x":1}"#.to_string()).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["echoed"]["x"], 1);

        let mut saw_start = false;
        let mut saw_exposure = false;
        let mut saw_end = false;
        while let Ok(e) = rx.try_recv() {
            match e {
                AgentEvent::ToolStart {
                    tool_name,
                    effect_contract,
                    memory_exposure,
                    ..
                } if tool_name == "echo" => {
                    saw_start = effect_contract == ToolEffectContract::pure();
                    saw_exposure = memory_exposure.argument_fields() == ["/x"];
                }
                AgentEvent::ToolEnd {
                    success, outcome, ..
                } => saw_end = success && outcome == crate::tools::types::ToolOutcome::Succeeded,
                _ => {}
            }
        }
        assert!(saw_start);
        assert!(saw_exposure);
        assert!(saw_end);
    }

    #[tokio::test]
    async fn durable_run_context_reaches_tool_handler() {
        struct CapturingHandler {
            observed: Arc<StdMutex<Option<ToolInvocationContext>>>,
        }

        #[async_trait::async_trait]
        impl ToolHandler for CapturingHandler {
            async fn execute(
                &self,
                input: &serde_json::Value,
                context: &ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                *self.observed.lock().unwrap() = Some(context.clone());
                Ok(input.clone())
            }
        }

        let observed = Arc::new(StdMutex::new(None));
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::GLOBAL,
                Tool {
                    name: "capture".into(),
                    description: "captures context".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(CapturingHandler {
                        observed: observed.clone(),
                    }),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        let context = RunContext::chat("thread-1", &FeatureSnapshot::default()).with_step(2);
        let tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            Some(context.clone()),
            None,
        );

        tools[0].call("{}".to_string()).await.unwrap();

        let invocation = observed.lock().unwrap().clone().unwrap();
        assert_eq!(invocation.run.as_ref(), Some(&context));
        assert_eq!(invocation.run_id(), Some(context.run_id.as_str()));
        assert!(invocation.invocation_id.is_some());
        assert_eq!(
            invocation.idempotency_key(),
            invocation.invocation_id.as_deref()
        );
    }

    #[tokio::test]
    async fn durable_graph_context_reaches_handler_and_stabilizes_event_id() {
        struct CapturingHandler {
            observed: Arc<StdMutex<Option<ToolInvocationContext>>>,
        }

        #[async_trait::async_trait]
        impl ToolHandler for CapturingHandler {
            async fn execute(
                &self,
                input: &serde_json::Value,
                context: &ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                *self.observed.lock().unwrap() = Some(context.clone());
                Ok(input.clone())
            }
        }

        let observed = Arc::new(StdMutex::new(None));
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::GLOBAL,
                Tool {
                    name: "capture_graph".into(),
                    description: "captures graph context".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::read_only(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(CapturingHandler {
                        observed: observed.clone(),
                    }),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        let graph_context = GraphToolInvocationContext::new("node-execution-1", "effect-key-1", 3);
        let (tx, mut rx) = broadcast::channel(16);
        let tools = build_tool_set_with_graph_context(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            Some(graph_context.clone()),
            Some(tx),
        );

        tools[0].call("{}".to_string()).await.unwrap();

        let invocation = observed.lock().unwrap().clone().unwrap();
        assert_eq!(
            invocation.invocation_id.as_deref(),
            Some("node-execution-1")
        );
        assert_eq!(invocation.idempotency_key(), Some("effect-key-1"));
        assert_eq!(invocation.graph, Some(graph_context));
        let start = rx.try_recv().unwrap();
        assert!(matches!(
            start,
            AgentEvent::ToolStart {
                tool_call_id,
                ..
            } if tool_call_id == "node-execution-1"
        ));
    }

    #[tokio::test]
    async fn list_tool_definitions_returns_shapes() {
        let registry = build_registry();
        let defs = list_tool_definitions(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
        );
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "echo");
    }

    #[tokio::test]
    async fn schema_validation_rejects_missing_required_fields() {
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::GLOBAL,
                Tool {
                    name: "greet".into(),
                    description: "greets someone".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "age": { "type": "integer" }
                        },
                        "required": ["name"]
                    }),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        let tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            None,
        );

        let out = tools[0].call(r#"{"age": 30}"#.to_string()).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["error"], true, "expected error, got: {out}");
        assert_eq!(
            parsed["category"], "invalid_args",
            "expected invalid_args, got: {out}"
        );
        assert!(
            parsed["message"]
                .as_str()
                .unwrap()
                .contains("schema validation"),
            "expected schema validation error, got: {out}"
        );
    }

    #[tokio::test]
    async fn schema_validation_accepts_valid_args() {
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::GLOBAL,
                Tool {
                    name: "greet".into(),
                    description: "greets someone".into(),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" }
                        },
                        "required": ["name"]
                    }),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                    effect: ToolEffectContract::pure(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        std::mem::forget(registration);
        let tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            None,
        );

        let out = tools[0]
            .call(r#"{"name": "World"}"#.to_string())
            .await
            .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["echoed"]["name"], "World");
    }

    #[tokio::test]
    async fn tools_outside_the_feature_scope_are_not_exposed() {
        let registry = Arc::new(ToolRegistry::new());
        let registration = registry
            .register_scoped(
                FeatureScopeId::new(7),
                Tool {
                    name: "write".into(),
                    description: "writes".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                    output_schema: serde_json::json!({"type": "object"}),
                    feature: FeatureId::new(WORKSPACE_WRITE).unwrap(),
                    effect: ToolEffectContract::non_idempotent_write(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(EchoHandler),
                },
            )
            .unwrap();
        let tools = build_tool_set(
            registry,
            FeatureScopeId::new(8),
            &crate::features::standard_snapshot(),
            None,
            None,
        );

        assert!(tools.is_empty());
        drop(registration);
    }

    #[tokio::test]
    async fn dispatched_failures_preserve_effect_uncertainty() {
        struct Fails;

        #[async_trait::async_trait]
        impl ToolHandler for Fails {
            async fn execute(
                &self,
                _input: &serde_json::Value,
                _context: &ToolInvocationContext,
            ) -> anyhow::Result<serde_json::Value> {
                anyhow::bail!("handler failed after dispatch")
            }
        }

        let registry = Arc::new(ToolRegistry::new());
        let mut registrations = Vec::new();
        for (name, effect) in [
            ("read", ToolEffectContract::read_only()),
            ("write", ToolEffectContract::idempotent_write()),
        ] {
            registrations.push(
                registry
                    .register_scoped(
                        FeatureScopeId::GLOBAL,
                        Tool {
                            name: name.into(),
                            description: name.into(),
                            input_schema: serde_json::json!({"type": "object"}),
                            output_schema: serde_json::json!({"type": "object"}),
                            feature: FeatureId::new(WORKSPACE_READ).unwrap(),
                            effect,
                            memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                            handler: Arc::new(Fails),
                        },
                    )
                    .unwrap(),
            );
        }
        let (tx, mut rx) = broadcast::channel(8);
        let mut tools = build_tool_set(
            registry,
            FeatureScopeId::GLOBAL,
            &crate::features::standard_snapshot(),
            None,
            Some(tx),
        );
        tools.sort_by_key(|tool| tool.name());

        tools[0].call("{}".into()).await.unwrap();
        tools[1].call("{}".into()).await.unwrap();

        let outcomes = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|event| match event {
                AgentEvent::ToolEnd {
                    tool_name, outcome, ..
                } => Some((tool_name, outcome)),
                _ => None,
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(outcomes["read"], ToolOutcome::FailedNoEffect);
        assert_eq!(outcomes["write"], ToolOutcome::EffectUnknown);
    }

    #[test]
    fn is_permanent_tool_error_detects_permission_denied() {
        assert!(is_permanent_tool_error("permission denied: write"));
        assert!(is_permanent_tool_error("Permission Denied"));
    }

    #[test]
    fn is_permanent_tool_error_detects_not_found() {
        assert!(is_permanent_tool_error("file not found"));
        assert!(is_permanent_tool_error("No such file or directory"));
    }

    #[test]
    fn is_permanent_tool_error_detects_schema_errors() {
        assert!(is_permanent_tool_error(
            "schema validation failed: missing required field"
        ));
    }

    #[test]
    fn is_permanent_tool_error_allows_transient_errors() {
        assert!(!is_permanent_tool_error("connection timed out"));
        assert!(!is_permanent_tool_error("network error"));
        assert!(!is_permanent_tool_error("internal error"));
    }

    #[test]
    fn retry_delay_increases_exponentially() {
        let d0 = retry_delay(0);
        let d1 = retry_delay(1);
        let d2 = retry_delay(2);
        assert_eq!(d0, Duration::from_millis(500));
        assert_eq!(d1, Duration::from_millis(1000));
        assert_eq!(d2, Duration::from_millis(2000));
    }

    #[test]
    fn retry_delay_caps_at_safe_value() {
        let d = retry_delay(100);
        assert!(d.as_secs() < 3600);
    }

    #[test]
    fn non_idempotent_effects_are_never_retried_internally() {
        assert_eq!(
            max_internal_retries(ToolEffectContract::non_idempotent_write()),
            0
        );
    }

    #[test]
    fn retry_safe_effects_retain_bounded_internal_retries() {
        assert_eq!(
            max_internal_retries(ToolEffectContract::pure()),
            MAX_RETRIES
        );
        assert_eq!(
            max_internal_retries(ToolEffectContract::read_only()),
            MAX_RETRIES
        );
        assert_eq!(
            max_internal_retries(ToolEffectContract::idempotent_write()),
            MAX_RETRIES
        );
    }

    #[test]
    fn categorize_tool_error_permission() {
        assert_eq!(
            categorize_tool_error("permission denied: write"),
            "permission"
        );
        assert_eq!(categorize_tool_error("Unauthorized access"), "permission");
    }

    #[test]
    fn categorize_tool_error_not_found() {
        assert_eq!(categorize_tool_error("file not found"), "not_found");
        assert_eq!(
            categorize_tool_error("No such file or directory"),
            "not_found"
        );
    }

    #[test]
    fn categorize_tool_error_invalid_args() {
        assert_eq!(
            categorize_tool_error("schema validation failed"),
            "invalid_args"
        );
    }

    #[test]
    fn categorize_tool_error_timeout() {
        assert_eq!(categorize_tool_error("operation timed out"), "timeout");
    }

    #[test]
    fn categorize_tool_error_generic() {
        assert_eq!(categorize_tool_error("something went wrong"), "execution");
    }

    #[test]
    fn format_tool_error_returns_valid_json() {
        let out = format_tool_error("read_file", "permission denied: /root", 0);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["error"], true);
        assert_eq!(parsed["tool"], "read_file");
        assert_eq!(parsed["category"], "permission");
        assert!(parsed["suggestion"].is_string());
    }

    #[test]
    fn format_tool_error_includes_retries() {
        let out = format_tool_error("my_tool", "connection failed", 2);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["retries"], 2);
    }

    #[test]
    fn format_tool_error_no_retries_omits_field() {
        let out = format_tool_error("my_tool", "error", 0);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(parsed.get("retries").is_none());
    }

    #[test]
    fn error_suggestion_for_known_categories() {
        assert!(error_suggestion("permission").is_some());
        assert!(error_suggestion("not_found").is_some());
        assert!(error_suggestion("invalid_args").is_some());
        assert!(error_suggestion("execution").is_none());
    }
}
