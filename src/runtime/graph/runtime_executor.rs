use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::core::Agent;
use crate::agent::types::{AgentConfig, AgentEvent, AgentRunBudget, TokenUsage};
use crate::features::{FeatureScopeId, FeatureSnapshot, KNOWLEDGE_MEMORY};
use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{
    AssistantMessage, ChatContentPart, ChatMessage, ChatRequest, StopReason, TaskType,
};
use crate::runtime::context::ContextCoordinator;
use crate::runtime::conversation::ConversationTurnRecord;
use crate::runtime::execution::ExecutionHandle;
use crate::runtime::run::{RunContext, RunKind};
use crate::tools::registry::{ToolRegistry, ToolSetSnapshot};
use crate::tools::types::{
    GraphToolInvocationContext, MemoryExposureContract, ToolEffectContract, ToolInvocationContext,
    ToolOutcome,
};
use crate::workflow::rhai_runtime::RhaiWorkflowEngine;
use mmdb::context::{HistoryKind, RecordPin, ToolOutcome as SavedToolOutcome};

use super::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use super::model::{EffectClass, NodeKind};
use super::planner::ToolContract;

mod work;
pub(crate) use work::WorkNodeExecutor;
pub(crate) const MAX_NODE_OUTPUT_BYTES: usize = 256 * 1024;

pub struct RuntimeGraphExecutor {
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
    rhai: RhaiWorkflowEngine,
    context: Option<Arc<ContextCoordinator>>,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    worker_feature_snapshot: Arc<FeatureSnapshot>,
}

impl RuntimeGraphExecutor {
    pub fn new(
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
    ) -> Self {
        let rhai = RhaiWorkflowEngine::new(
            registry.clone(),
            router.clone(),
            feature_scope,
            feature_snapshot.clone(),
        );
        let worker_feature_snapshot = Arc::new(
            feature_snapshot
                .attenuate(
                    "worker",
                    &[
                        crate::features::WORKSPACE_READ,
                        crate::features::WORKSPACE_WRITE,
                    ],
                )
                .expect("worker features are an attenuation of the runtime profile"),
        );
        Self {
            registry,
            router,
            rhai,
            context: None,
            feature_scope,
            feature_snapshot,
            worker_feature_snapshot,
        }
    }

    pub fn with_context(mut self, context: Arc<ContextCoordinator>) -> Self {
        self.rhai = self.rhai.with_context(context.clone());
        self.context = Some(context);
        self
    }

    async fn execute_tool(
        feature_scope: FeatureScopeId,
        features: &FeatureSnapshot,
        request: &NodeExecutionRequest,
        tools: &ToolSetSnapshot,
        tool_name: &str,
        expected_schema_hash: Option<&str>,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let tool = tools.get(tool_name).ok_or_else(|| {
            NodeExecutionFailure::permanent("incompatible_tool", format!("unknown tool: {tool_name}"))
        })?;
        if !tool.effect.accepts_graph_declaration(request.node.effect_class) {
            return Err(NodeExecutionFailure::permanent(
                "effect_contract_mismatch",
                format!(
                    "graph declares {:?} for tool '{tool_name}', but contract is {:?}",
                    request.node.effect_class, tool.effect.effect_class
                ),
            ));
        }
        if request.node.effect_class == EffectClass::IdempotentWrite
            && !tool.effect.supports_idempotency_key
        {
            return Err(NodeExecutionFailure::permanent(
                "incompatible_tool",
                format!("tool '{tool_name}' does not support idempotency keys"),
            ));
        }
        if let Some(expected_hash) = expected_schema_hash {
            ensure_tool_schema_hash(
                tool_name,
                &tool.input_schema,
                &tool.output_schema,
                tool.effect,
                expected_hash,
            )?;
        }
        validate_tool_input_schema(tool_name, &tool.input_schema, &tool.output_schema, &request.input)?;
        let idempotency_key = request
            .idempotency_key
            .clone()
            .unwrap_or_else(|| request.execution_id.clone());
        let tools = tools
            .for_graph_tool(tool_name)
            .map_err(|e| NodeExecutionFailure::permanent("node_grant", e.to_string()))?;
        let execution = tools.execution().cloned();
        let run = execution
            .as_ref()
            .map(|e| e.run().clone())
            .unwrap_or_else(|| {
                RunContext::external(&request.session_id, &request.run_id, features)
                    .with_topic(request.topic_id)
            });
        let context = ToolInvocationContext::new(feature_scope, features)
            .with_run(run)
            .with_execution(execution)
            .with_invocation_id(request.execution_id.clone())
            .with_graph(GraphToolInvocationContext::new(
                request.execution_id.clone(),
                idempotency_key,
                request.attempt,
            ));
        let result = tools.execute(tool_name, &request.input, &context).await;
        if !result.success {
            let message = result.error.unwrap_or_else(|| "tool failed".to_string());
            return Err(match result.outcome {
                ToolOutcome::RejectedBeforeDispatch => NodeExecutionFailure::permanent(
                    if message.contains("feature scope") {
                        "feature_unavailable"
                    } else {
                        "incompatible_tool"
                    },
                    message,
                ),
                ToolOutcome::FailedNoEffect => {
                    NodeExecutionFailure::post_dispatch_permanent("tool_failed", message)
                }
                _ => NodeExecutionFailure::effect_unknown("tool_effect_unknown", message),
            });
        }
        Ok(NodeExecutionOutput {
            context_sources: result.context_sources,
            output: result.output,
            external_receipt_id: None,
        })
    }

    async fn execute_restricted_agent(
        &self,
        request: &NodeExecutionRequest,
        prompt: &str,
        output_schema: Option<&Value>,
        input: &Value,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let input_text = serde_json::to_string(input)
            .map_err(|error| NodeExecutionFailure::permanent("invalid_input", error.to_string()))?;
        let run = RunContext::external(&request.session_id, &request.run_id, &self.feature_snapshot)
            .with_topic(request.topic_id);
        let (prefix, sources) = if let Some(context) = self
            .context
            .as_ref()
            .filter(|_| self.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY))
        {
            context
                .recall_prefix_with_sources(&run, prompt.chars().take(4096).collect(), None)
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_read", error.to_string()))?
        } else {
            (String::new(), Vec::new())
        };
        let messages = vec![ChatMessage::User(format!("{prompt}\n\nInput:\n{input_text}\n\n{prefix}"))];
        if let Some(context) = &self.context {
            context
                .append_with_sources(
                    &run,
                    format!("{}:model:input", request.execution_id),
                    HistoryKind::Notice,
                    json!({ "model_request": messages, "output_schema": output_schema }),
                    sources.clone(),
                )
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_write", error.to_string()))?;
        }
        let result = self
            .router
            .chat(ChatRequest {
                messages,
                task_type: TaskType::General,
                system_prompt: Some(
                    "You are a restricted workflow node. Do not call tools. Return only the requested result."
                        .to_string(),
                ),
                max_tokens: None,
                temperature: Some(0.0),
                tools: Vec::new(),
                reasoning_effort: None,
            })
            .await;
        if let Some(context) = &self.context {
            let payload = match &result {
                Ok(response) => json!({ "model_response": response }),
                Err(error) => json!({ "model_error": error.to_string() }),
            };
            context
                .append_with_sources(
                    &run,
                    format!("{}:model:result", request.execution_id),
                    HistoryKind::Notice,
                    payload,
                    sources.clone(),
                )
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_write", error.to_string()))?;
        }
        let response =
            result.map_err(|error| NodeExecutionFailure::transient("llm_error", error.to_string()))?;
        let output = finish_restricted_agent_response(response, output_schema, false)?;
        Ok(NodeExecutionOutput {
            context_sources: sources,
            output,
            external_receipt_id: None,
        })
    }

    async fn execute_legacy(
        &self,
        request: &NodeExecutionRequest,
        adapter: &str,
        config: &Value,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        if adapter == "rhai" {
            let script = config.get("script").and_then(Value::as_str).ok_or_else(|| {
                NodeExecutionFailure::permanent("invalid_legacy_adapter", "Rhai adapter config is missing script")
            })?;
            let name = config.get("name").and_then(Value::as_str).unwrap_or("inline");
            let output = if let Some(context) = &self.context {
                let mut run = RunContext::external(
                    &request.session_id,
                    &request.execution_id,
                    &self.feature_snapshot,
                )
                .with_topic(request.topic_id);
                run.parent_run_id = Some(request.run_id.clone());
                self.rhai.execute_script_output(script, name, context.clone(), run).await
            } else {
                self.rhai.execute_script(script, name).await.map(|value| crate::tools::types::DerivedToolOutput {
                    value,
                    sources: Vec::new(),
                })
            }
            .map_err(|error| classify_failure(request.node.effect_class, error.to_string()))?;
            return Ok(NodeExecutionOutput {
                context_sources: output.sources,
                output: output.value,
                external_receipt_id: None,
            });
        }
        if adapter != "agent" {
            return Err(NodeExecutionFailure::permanent(
                "invalid_legacy_adapter",
                format!("unsupported legacy adapter '{adapter}'"),
            ));
        }
        let prompt = config
            .get("prompt")
            .or_else(|| config.pointer("/step/prompt"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                NodeExecutionFailure::permanent("invalid_legacy_adapter", "agent adapter config is missing prompt")
            })?
            .to_string();
        let mut run_context = RunContext::external(
            &request.session_id,
            &request.execution_id,
            &self.worker_feature_snapshot,
        )
        .with_topic(request.topic_id);
        run_context.parent_run_id = Some(request.run_id.clone());
        let recall_memory = self.worker_feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY);
        let config = AgentConfig {
            run_budget: AgentRunBudget {
                max_duration: request.node.timeout_ms.map(std::time::Duration::from_millis),
                ..Default::default()
            },
            feature_scope: self.feature_scope,
            feature_snapshot: self.worker_feature_snapshot.clone(),
            system_prompt: config.get("systemPrompt").and_then(Value::as_str).unwrap_or_default().to_string(),
            ..Default::default()
        };
        let mode = match &self.context {
            Some(context) => DurableTurnMode::Turn { context, run: run_context.clone(), recall_memory },
            None => DurableTurnMode::None,
        };
        let turn = run_durable_subagent_turn(
            self.router.clone(),
            self.registry.clone(),
            config,
            &prompt,
            mode,
            Some(run_context),
            false,
        )
        .await
        .map_err(|error| match error {
            DurableTurnError::Preflight(e) => NodeExecutionFailure::permanent("context_preflight", e.to_string()),
            DurableTurnError::PostDispatch { projection: true, error, .. } => {
                NodeExecutionFailure::permanent("context_projection", error.to_string())
            }
            DurableTurnError::PostDispatch { error, .. } => {
                classify_failure(request.node.effect_class, error.to_string())
            }
        })?;
        Ok(NodeExecutionOutput {
            context_sources: turn.context_sources,
            output: json!({ "text": turn.text.unwrap_or_else(|| "(no output)".to_string()) }),
            external_receipt_id: None,
        })
    }

    async fn execute_leaf(
        &self,
        request: NodeExecutionRequest,
        tools: &ToolSetSnapshot,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        match &request.node.kind {
            NodeKind::Tool { tool_name, tool_schema_hash } => {
                Self::execute_tool(
                    self.feature_scope,
                    &self.feature_snapshot,
                    &request,
                    tools,
                    tool_name,
                    tool_schema_hash.as_deref(),
                )
                .await
            }
            NodeKind::RestrictedAgent { prompt, allowed_tools, output_schema }
                if allowed_tools.is_empty() =>
            {
                self.execute_restricted_agent(&request, prompt, output_schema.as_ref(), &request.input)
                    .await
            }
            NodeKind::RestrictedAgent { .. } => Err(NodeExecutionFailure::permanent(
                "restricted_agent_tools_forbidden",
                "restricted agent nodes cannot contain tools",
            )),
            NodeKind::OpaqueLegacy { adapter, config } => {
                self.execute_legacy(&request, adapter, config).await
            }
            NodeKind::Guard { .. } | NodeKind::Approval { .. } => Err(NodeExecutionFailure::permanent(
                "control_node_dispatched",
                "graph control node was incorrectly dispatched to the leaf executor",
            )),
        }
    }
}

pub(crate) fn tool_set_contracts(snapshot: &ToolSetSnapshot) -> anyhow::Result<Vec<ToolContract>> {
    snapshot
        .list_tools()
        .into_iter()
        .map(|tool| {
            let schema_hash = tool_contract_schema_hash(&tool.input_schema, &tool.output_schema, tool.effect)?;
            Ok(ToolContract {
                name: tool.name,
                feature: tool.feature,
                description: tool.description,
                input_schema: tool.input_schema,
                output_schema: tool.output_schema,
                schema_hash: Some(schema_hash),
                effect_class: tool.effect.effect_class,
                supports_idempotency: tool.effect.supports_idempotency_key,
            })
        })
        .collect()
}

#[async_trait]
impl GraphNodeExecutor for RuntimeGraphExecutor {
    async fn current_tool_contracts(&self) -> anyhow::Result<Vec<ToolContract>> {
        let snapshot = self.registry.snapshot(self.feature_scope, &self.feature_snapshot);
        tool_set_contracts(&snapshot)
    }

    fn effect_identity(&self, node: &super::model::GraphNode, input: &Value) -> anyhow::Result<String> {
        let value = if let NodeKind::Tool { tool_name, .. } = &node.kind {
            let tool = self
                .registry
                .snapshot(self.feature_scope, &self.feature_snapshot)
                .get(tool_name)
                .ok_or_else(|| anyhow::anyhow!("tool unavailable for effect comparison"))?;
            json!({"tool": tool_name, "input": tool.handler.effect_input(input)?})
        } else {
            json!({"kind": node.kind, "input": input})
        };
        super::binding::stable_hash(&value)
    }

    async fn execute(
        &self,
        request: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let run = RunContext::external(&request.session_id, &request.run_id, &self.feature_snapshot)
            .with_topic(request.topic_id);
        let call_id = request.execution_id.clone();
        let name = match &request.node.kind {
            NodeKind::Tool { tool_name, .. } => tool_name.clone(),
            _ => format!("graph:{}", request.node.node_id),
        };
        let effect = ToolEffectContract {
            effect_class: request.node.effect_class,
            ..ToolEffectContract::default()
        };
        if let Some(context) = &self.context {
            record_durable_tool_start(
                context,
                &run,
                format!("{call_id}:leaf:call"),
                &call_id,
                &name,
                &request.input,
                effect,
                MemoryExposureContract::none(),
            )
            .await
            .map_err(|(code, error)| NodeExecutionFailure::permanent(code, error.to_string()))?;
        }
        let tools = self.registry.snapshot(self.feature_scope, &self.feature_snapshot);
        let result = self.execute_leaf(request.clone(), &tools).await;
        if let Some(context) = &self.context {
            let (output, outcome, error) = match &result {
                Ok(output) => (output.output.clone(), ToolOutcome::Succeeded, None),
                Err(error) => (
                    Value::Null,
                    if error.effect_unknown {
                        ToolOutcome::EffectUnknown
                    } else if error.effect_may_have_started {
                        ToolOutcome::FailedNoEffect
                    } else {
                        ToolOutcome::RejectedBeforeDispatch
                    },
                    Some(error.to_string()),
                ),
            };
            record_durable_tool_end(
                context,
                &run,
                format!("{call_id}:leaf:result"),
                &call_id,
                &name,
                output.to_string(),
                outcome == ToolOutcome::Succeeded,
                outcome,
                error,
                result.as_ref().map(|o| o.context_sources.clone()).unwrap_or_default(),
            )
            .await
            .map_err(|(code, error)| post_dispatch_failure(request.node.effect_class, code, error))?;
        }
        let output = result?;
        match &request.node.kind {
            NodeKind::Tool { tool_name, .. } => {
                finalize_tool_output(&tools, tool_name, output, request.node.effect_class)
            }
            _ => {
                let mut bounded = bounded_output(output.output, request.node.effect_class)?;
                bounded.context_sources = output.context_sources;
                bounded.external_receipt_id = output.external_receipt_id;
                Ok(bounded)
            }
        }
    }
}

pub(crate) fn finalize_tool_output(
    tools: &ToolSetSnapshot,
    tool_name: &str,
    output: NodeExecutionOutput,
    effect_class: EffectClass,
) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
    if let Some(tool) = tools.get(tool_name) {
        validate_tool_output_schema(tool_name, &tool.output_schema, &output.output, effect_class)?;
    }
    let mut bounded = bounded_output(output.output, effect_class)?;
    bounded.context_sources = output.context_sources;
    bounded.external_receipt_id = output.external_receipt_id;
    Ok(bounded)
}

pub(crate) enum DurableTurnMode<'a> {
    None,
    Turn {
        context: &'a Arc<ContextCoordinator>,
        run: RunContext,
        recall_memory: bool,
    },
    WorkChild {
        context: &'a Arc<ContextCoordinator>,
        lease: &'a ExecutionHandle,
        sources: Vec<RecordPin>,
    },
}

pub(crate) struct DurableTurnOutput {
    pub text: Option<String>,
    pub context_sources: Vec<RecordPin>,
    pub usage: Option<TokenUsage>,
    pub error_event: Option<String>,
}

pub(crate) enum DurableTurnError {
    Preflight(anyhow::Error),
    PostDispatch {
        error: anyhow::Error,
        dispatched_tools: bool,
        projection: bool,
    },
}

impl From<DurableTurnError> for anyhow::Error {
    fn from(value: DurableTurnError) -> Self {
        match value {
            DurableTurnError::Preflight(e) | DurableTurnError::PostDispatch { error: e, .. } => e,
        }
    }
}

pub(crate) async fn run_durable_subagent_turn(
    router: Arc<LlmRouter>,
    registry: Arc<ToolRegistry>,
    config: AgentConfig,
    prompt: &str,
    mode: DurableTurnMode<'_>,
    fallback_run: Option<RunContext>,
    require_nonempty: bool,
) -> Result<DurableTurnOutput, DurableTurnError> {
    let agent = Agent::new(router, registry, config);
    let mut rx = agent.subscribe();
    let mut context_sources = Vec::new();
    let mut delta_text = String::new();
    let mut usage = None;
    let mut error_event = None;

    let durable_setup = match mode {
        DurableTurnMode::None => {
            let outcome = match fallback_run {
                Some(run) => {
                    agent
                        .prompt_turn(crate::agent::core::TurnInput {
                            canonical_parts: vec![ChatContentPart::text(prompt)],
                            run_context: Some(run),
                            ..Default::default()
                        })
                        .await
                }
                None => agent.prompt(prompt).await,
            };
            outcome.map_err(|error| DurableTurnError::PostDispatch {
                error,
                dispatched_tools: false,
                projection: false,
            })?;
            None
        }
        DurableTurnMode::Turn { context, run, recall_memory } => {
            let parts = vec![ChatContentPart::text(prompt)];
            let turn = context
                .begin_turn(
                    run.clone(),
                    parts.clone(),
                    ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Subagent, prompt),
                    None,
                )
                .await
                .map_err(DurableTurnError::Preflight)?;
            turn.add_context_sources(vec![turn.user.pin.clone()])
                .await
                .map_err(DurableTurnError::Preflight)?;
            let mut prefixes = Vec::new();
            if recall_memory {
                let (prefix, selected) = context
                    .recall_prefix_with_sources(&run, prompt.chars().take(4096).collect(), Some(turn.user.pin.clone()))
                    .await
                    .map_err(DurableTurnError::Preflight)?;
                turn.add_context_sources(selected)
                    .await
                    .map_err(DurableTurnError::Preflight)?;
                prefixes.push(ChatContentPart::text(prefix));
            }
            Some((context, turn, run, parts, prefixes))
        }
        DurableTurnMode::WorkChild { context, lease, sources } => {
            let parts = vec![ChatContentPart::text(prompt)];
            let turn = context
                .begin_work_child(lease, prompt, sources)
                .await
                .map_err(DurableTurnError::Preflight)?;
            Some((context, turn, lease.run().clone(), parts, Vec::new()))
        }
    };

    if let Some((context, turn, run, parts, prefixes)) = durable_setup {
        if let Err(error) = agent
            .prompt_turn(crate::agent::core::TurnInput {
                canonical_parts: parts,
                ephemeral_prefixes: prefixes,
                run_context: Some(run),
                context: Some(turn.clone()),
                ..Default::default()
            })
            .await
        {
            return Err(DurableTurnError::PostDispatch {
                error,
                dispatched_tools: turn.has_dispatched_tools().await,
                projection: false,
            });
        }
        context_sources = turn.context_sources().await;
        let (completed, _) = turn.projected_turn().await;
        context
            .runtime
            .cache_conversation_turn(&completed)
            .map_err(|error| DurableTurnError::PostDispatch {
                error,
                dispatched_tools: false,
                projection: true,
            })?;
    }

    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::TextDelta { delta } => delta_text.push_str(&delta),
            AgentEvent::Done { usage: u, .. } => {
                usage = u;
                break;
            }
            AgentEvent::Error { message } => {
                error_event = Some(message);
                break;
            }
            _ => {}
        }
    }
    let message_text = agent
        .messages()
        .await
        .into_iter()
        .rev()
        .find(|m| m.role() == "assistant")
        .map(|m| m.text_for_storage())
        .or_else(|| (!delta_text.is_empty()).then_some(delta_text));
    if require_nonempty && message_text.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return Err(DurableTurnError::PostDispatch {
            error: anyhow::anyhow!("delegate finished without an answer"),
            dispatched_tools: false,
            projection: false,
        });
    }
    Ok(DurableTurnOutput {
        text: message_text,
        context_sources,
        usage,
        error_event,
    })
}

pub(crate) async fn record_durable_tool_start(
    context: &ContextCoordinator,
    run: &RunContext,
    idempotency_key: String,
    call_id: &str,
    tool_name: &str,
    arguments: &Value,
    effect_contract: ToolEffectContract,
    memory_exposure: MemoryExposureContract,
) -> Result<(), (&'static str, anyhow::Error)> {
    let encoded = serde_json::to_value(AgentEvent::ToolStart {
        tool_call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.clone(),
        effect_contract,
        memory_exposure: memory_exposure.clone(),
    })
    .map_err(|e| ("context_encode", e.into()))?;
    context
        .append(
            run,
            idempotency_key,
            HistoryKind::ToolCall {
                message_id: None,
                call_id: call_id.to_owned(),
                tool_name: tool_name.to_owned(),
            },
            encoded,
        )
        .await
        .map_err(|e| ("context_write", e))?;
    context
        .runtime
        .record_tool_call_start(
            &run.session_id,
            &run.run_id,
            call_id,
            tool_name,
            arguments,
            effect_contract,
            memory_exposure,
            true,
        )
        .await
        .map_err(|e| ("context_projection", e))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_durable_tool_end(
    context: &ContextCoordinator,
    run: &RunContext,
    idempotency_key: String,
    call_id: &str,
    tool_name: &str,
    result_str: String,
    success: bool,
    outcome: ToolOutcome,
    error: Option<String>,
    sources: Vec<RecordPin>,
) -> Result<(), (&'static str, anyhow::Error)> {
    let history_outcome = match outcome {
        ToolOutcome::Succeeded => SavedToolOutcome::Succeeded,
        ToolOutcome::EffectUnknown => SavedToolOutcome::EffectUnknown,
        ToolOutcome::FailedNoEffect => SavedToolOutcome::FailedNoEffect,
        ToolOutcome::RejectedBeforeDispatch => SavedToolOutcome::RejectedBeforeDispatch,
    };
    let encoded = serde_json::to_value(AgentEvent::ToolEnd {
        tool_call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        result: result_str.clone(),
        success,
        outcome,
        error: error.clone(),
    })
    .map_err(|e| ("context_encode", e.into()))?;
    context
        .append_with_sources(
            run,
            idempotency_key,
            HistoryKind::ToolResult {
                call_id: call_id.to_owned(),
                outcome: history_outcome,
            },
            encoded,
            sources,
        )
        .await
        .map_err(|e| ("context_write", e))?;
    context
        .runtime
        .record_tool_call_end(call_id, &result_str, outcome, error.as_deref())
        .await
        .map_err(|e| ("context_projection", e))
}

fn finish_restricted_agent_response(
    response: AssistantMessage,
    output_schema: Option<&Value>,
    check_stop_reason: bool,
) -> Result<Value, NodeExecutionFailure> {
    if check_stop_reason && response.stop_reason != StopReason::Stop {
        return Err(NodeExecutionFailure::permanent(
            "incomplete_model_node",
            format!("incomplete model node: {}", response.stop_reason),
        ));
    }
    if !response.tool_calls.is_empty() {
        return Err(NodeExecutionFailure::permanent(
            "restricted_agent_tool_call",
            "restricted agent attempted a tool call",
        ));
    }
    let content = response.content.unwrap_or_default();
    if let Some(schema) = output_schema {
        let parsed: Value = serde_json::from_str(&content).map_err(|error| {
            NodeExecutionFailure::permanent(
                "invalid_agent_output",
                format!("restricted agent did not return valid JSON: {error}"),
            )
        })?;
        validate_schema(
            schema,
            &parsed,
            "invalid_output_schema",
            "invalid_agent_output",
            "restricted-agent output",
            EffectClass::Pure,
            false,
        )?;
        Ok(parsed)
    } else {
        Ok(json!({ "text": content }))
    }
}

fn validate_schema(
    schema: &Value,
    instance: &Value,
    schema_code: &str,
    value_code: &str,
    label: &str,
    effect_class: EffectClass,
    post_dispatch: bool,
) -> Result<(), NodeExecutionFailure> {
    let fail = |code: &str, msg: String| {
        if post_dispatch {
            post_dispatch_failure(effect_class, code, msg)
        } else {
            NodeExecutionFailure::permanent(code, msg)
        }
    };
    let validator =
        jsonschema::Validator::new(schema).map_err(|e| fail(schema_code, format!("{label} has invalid schema: {e}")))?;
    validator
        .validate(instance)
        .map_err(|e| fail(value_code, format!("{label} failed schema validation: {e}")))
}

pub(crate) fn validate_tool_output_schema(
    tool_name: &str,
    schema: &Value,
    output: &Value,
    effect_class: EffectClass,
) -> Result<(), NodeExecutionFailure> {
    validate_schema(
        schema,
        output,
        "incompatible_tool",
        "invalid_tool_output",
        &format!("tool '{tool_name}' output"),
        effect_class,
        true,
    )
}

fn validate_tool_input_schema(
    tool_name: &str,
    input_schema: &Value,
    output_schema: &Value,
    input: &Value,
) -> Result<(), NodeExecutionFailure> {
    jsonschema::Validator::new(output_schema).map_err(|error| {
        NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!("tool '{tool_name}' has an invalid output schema: {error}"),
        )
    })?;
    validate_schema(
        input_schema,
        input,
        "incompatible_tool",
        "invalid_tool_input",
        &format!("tool '{tool_name}' input"),
        EffectClass::Pure,
        false,
    )
}

pub(crate) fn bounded_output(
    output: Value,
    effect_class: EffectClass,
) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
    let encoded = serde_json::to_vec(&output)
        .map_err(|e| post_dispatch_failure(effect_class, "invalid_output", e.to_string()))?;
    if encoded.len() > MAX_NODE_OUTPUT_BYTES {
        return Err(post_dispatch_failure(
            effect_class,
            "output_too_large",
            format!("node output is {} bytes; maximum is {MAX_NODE_OUTPUT_BYTES}", encoded.len()),
        ));
    }
    Ok(NodeExecutionOutput {
        context_sources: Vec::new(),
        output,
        external_receipt_id: None,
    })
}

pub(crate) fn post_dispatch_failure(
    effect_class: EffectClass,
    code: impl Into<String>,
    error: impl std::fmt::Display,
) -> NodeExecutionFailure {
    let message = error.to_string();
    if effect_class.is_write() {
        NodeExecutionFailure::effect_unknown(code, message)
    } else {
        NodeExecutionFailure::permanent(code, message)
    }
}

fn ensure_tool_schema_hash(
    tool_name: &str,
    input_schema: &Value,
    output_schema: &Value,
    effect: ToolEffectContract,
    expected_schema_hash: &str,
) -> Result<(), NodeExecutionFailure> {
    let actual = tool_contract_schema_hash(input_schema, output_schema, effect).map_err(|error| {
        NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!("cannot hash current schema for tool '{tool_name}': {error}"),
        )
    })?;
    if actual == expected_schema_hash {
        Ok(())
    } else {
        Err(NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!("tool schema changed for '{tool_name}': expected {expected_schema_hash}, got {actual}"),
        ))
    }
}

pub(crate) fn tool_contract_schema_hash(
    input_schema: &Value,
    output_schema: &Value,
    effect: ToolEffectContract,
) -> anyhow::Result<String> {
    let encoded = serde_json::to_vec(&json!({
        "input": input_schema,
        "output": output_schema,
        "effect": effect,
    }))?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

fn classify_failure(effect_class: EffectClass, message: String) -> NodeExecutionFailure {
    if effect_class == EffectClass::NonIdempotentWrite {
        return NodeExecutionFailure::effect_unknown("effect_unknown", message);
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("unknown tool") || lower.contains("not available in this feature scope") {
        return NodeExecutionFailure::permanent("incompatible_tool", message);
    }
    if ["timeout", "timed out", "connection", "429", "500", "502", "503", "504", "unavailable", "temporary"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        NodeExecutionFailure::transient("transient", message)
    } else {
        NodeExecutionFailure::post_dispatch_permanent("execution_failed", message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::agent_loop::{AgentRunOutput, AgentRunParams};
    use crate::llm::providers::LlmAdapter;
    use crate::llm::registry::{Registry, RoutedModel};
    use crate::llm::types::{AssistantMessage, LlmConfig, ModelInfo, ProviderId, StopReason};
    use crate::runtime::graph::model::{GraphDefinition, GraphRunStatus};
    use crate::runtime::graph::{GraphEngine, GraphStore, LlmGraphPlanner};
    use crate::runtime::store::RuntimeStore;
    use mmdb::context::{ContextError, HistoryKind, InformationKind, ObjectInput, TypeDefinition};
    use mmdb::{Actor, Database, OperationId, Scope, TemporalFacts};
    use miumiu_contracts::model::ModelMessage;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    const QUERY: &str = "zircon_project deployment constraint";
    const KNOWLEDGE: &str = "PERSONAL_KNOWLEDGE_ONLY_7309";
    const ANSWER: &str = "retained model original";

    struct CapturingAdapter {
        requests: Mutex<Vec<Value>>,
        response: Mutex<String>,
    }

    #[async_trait]
    impl LlmAdapter for CapturingAdapter {
        fn provider(&self) -> ProviderId {
            ProviderId::OpenAi
        }

        async fn chat(&self, _: &RoutedModel, _: &str, req: ChatRequest) -> anyhow::Result<AssistantMessage> {
            self.requests.lock().unwrap().push(serde_json::to_value(req)?);
            Ok(AssistantMessage {
                usage: None,
                content: Some(self.response.lock().unwrap().clone()),
                tool_calls: Vec::new(),
                stop_reason: StopReason::Stop,
            })
        }

        async fn run_agent(
            &self,
            _: &RoutedModel,
            _: &str,
            params: AgentRunParams,
            _: &dyn miumiu_contracts::agent_loop::AgentLoop,
        ) -> anyhow::Result<AgentRunOutput> {
            self.requests.lock().unwrap().push(json!({
                "prompt": params.prompt,
                "memoryEnabled": params.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY),
            }));
            let answer = ModelMessage::assistant(ANSWER);
            if let Some(context) = &params.context {
                context.emit(AgentEvent::TextDelta { delta: ANSWER.into() }).await?;
                context.finish_model(&answer).await?;
            }
            let mut history = params.history;
            history.extend([params.prompt, answer]);
            Ok(AgentRunOutput {
                history,
                stop_reason: StopReason::Stop,
                usage: Default::default(),
                compaction_summary: None,
            })
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        context: Arc<ContextCoordinator>,
        registry: Arc<ToolRegistry>,
        features: Arc<FeatureSnapshot>,
        router: Arc<LlmRouter>,
        adapter: Arc<CapturingAdapter>,
        knowledge: RecordPin,
        _reg_tool: Option<crate::tools::registry::ToolRegistration>,
    }

    impl Fixture {
        async fn new(features: FeatureSnapshot, register_context_tool: bool) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let database = Arc::new(Database::create(temp.path().join("context")).unwrap());
            let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
            let context = ContextCoordinator::new(database, runtime).unwrap();
            let registry = Arc::new(ToolRegistry::new());
            let _reg_tool = register_context_tool.then(|| registry.register_scoped(FeatureScopeId::GLOBAL, context.tool()).unwrap());

            let seed_run = RunContext::chat("knowledge-source", &crate::features::standard_snapshot());
            let seed = context.append(&seed_run, "source".into(), HistoryKind::Notice, json!({"evidence": "saved"})).await.unwrap();
            let knowledge = save_note(&context, &seed_run, &format!("{QUERY}: {KNOWLEDGE}"), vec![seed.pin]).await;
            assert!(context.recall(&seed_run, QUERY.into()).await.unwrap().hits.iter().any(|h| h.record.header.pin == knowledge));

            let config: LlmConfig = serde_json::from_value(json!({
                "providers": {"openai": {"apiKey": "test-only"}},
                "routing": {"chat": {"provider": "openai", "model": "capture"}, "general": {"provider": "openai", "model": "capture"}}
            })).unwrap();
            let model: ModelInfo = serde_json::from_value(json!({
                "id": "capture", "provider": "openai", "name": "Capture",
                "limit": {"context": 100000, "output": 4096},
                "capabilities": {"tools": true, "reasoning": false, "attachment": false, "modalities": {"input": ["text"], "output": ["text"]}}
            })).unwrap();
            let adapter = Arc::new(CapturingAdapter { requests: Mutex::new(Vec::new()), response: Mutex::new(ANSWER.into()) });
            let router = Arc::new(LlmRouter::with_adapters(Arc::new(Registry::build(vec![model], &config).unwrap()), [adapter.clone() as Arc<dyn LlmAdapter>]));
            Self { _temp: temp, context, registry, features: Arc::new(features), router, adapter, knowledge, _reg_tool }
        }

        fn executor(&self) -> RuntimeGraphExecutor {
            RuntimeGraphExecutor::new(self.registry.clone(), self.router.clone(), FeatureScopeId::GLOBAL, self.features.clone())
                .with_context(self.context.clone())
        }

        async fn assert_leaf_recall(&self, node: Value, recalled: bool) {
            let output = self.executor().execute(NodeExecutionRequest {
                execution_id: "recall-run:node".into(), run_id: "recall-run".into(), session_id: "recall-session".into(), topic_id: None,
                plan_revision: 1, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
                input: json!({}), attempt: 1, idempotency_key: None,
            }).await.unwrap();
            let requests = self.adapter.requests.lock().unwrap().clone();
            assert_eq!((requests.len(), requests[0].to_string().contains(KNOWLEDGE), output.context_sources.contains(&self.knowledge)), (1, recalled, recalled));
            let history = self.context.history("recall-session", 0, 100).await.unwrap();
            let originals = history.entries.iter().filter_map(|h| futures::executor::block_on(self.context.read_json(h)).ok()).map(|v| v.to_string()).collect::<String>();
            assert!(originals.contains(QUERY) && originals.contains(ANSWER) && originals.contains(KNOWLEDGE) == recalled);
        }
    }

    async fn save_note(context: &ContextCoordinator, run: &RunContext, text: &str, sources: Vec<RecordPin>) -> RecordPin {
        let native = context.database.memory().scoped(context.access(Some(run), Actor::System)).unwrap();
        let type_pin = native.define_type(OperationId::new(), TypeDefinition::note(Scope::Personal)).unwrap().pin;
        native.save_object(OperationId::new(), ObjectInput {
            type_pin, scope: Scope::Personal, properties: BTreeMap::from([("text".into(), json!(text))]),
            sources, information: InformationKind::Observation, temporal: TemporalFacts::observed_at(1),
        }).unwrap().pin
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_and_rhai_context_inspect_follow_source_purge() {
        for through_rhai in [false, true] {
            let f = Fixture::new(crate::features::standard_snapshot(), true).await;
            let run = RunContext::chat("graph-inspect-purge", &f.features);
            let seed = f.context.append(&run, "seed".into(), HistoryKind::Notice, json!({"task": "inspect"})).await.unwrap();
            let text = "private-graph-copy-完整原文;".repeat(512);
            let source = save_note(&f.context, &run, &text, vec![seed.pin]).await;
            let input = json!({"request":{"command": "inspect", "pin": source}});
            let node = if through_rhai {
                let args = input.to_string().replace('{', "#{");
                json!({"nodeId": "script", "kind": "opaqueLegacy", "adapter": "rhai", "config": {"script": format!(r#"let inspected = tool_call("context", {args}); #{{copied: inspected.body.value.text}}"#)}, "effectClass": "idempotentWrite"})
            } else {
                json!({"nodeId": "inspect", "kind": "tool", "toolName": "context", "effectClass": "idempotentWrite"})
            };
            let out = f.executor().execute(NodeExecutionRequest {
                execution_id: format!("{}:inspect", run.run_id), run_id: run.run_id.clone(), session_id: run.session_id.clone(), topic_id: run.topic_id,
                plan_revision: 0, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
                input: if through_rhai { json!({}) } else { input }, attempt: 1, idempotency_key: None,
            }).await.unwrap();
            let returned = f.context.append_with_sources(&run, "ret".into(), HistoryKind::Notice, out.output, out.context_sources).await.unwrap();
            f.context.database.context(f.context.access(None, Actor::User)).unwrap().purge(OperationId::new(), source.clone()).unwrap();
            assert!(matches!(f.context.read_payload(returned.pin, 0, 4096).await.unwrap_err().downcast_ref::<ContextError>(), Some(ContextError::Unavailable(_))));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_gates_and_leaf_boundaries() {
        for enabled in [false, true] {
            let features = if enabled { crate::features::standard_snapshot() } else { crate::features::minimal_profile().snapshot().unwrap() };
            Fixture::new(features.clone(), false).await.assert_leaf_recall(
                json!({"nodeId": "reason", "kind": "restrictedAgent", "prompt": QUERY, "allowedTools": [], "effectClass": "pure"}),
                enabled,
            ).await;

            let f = Fixture::new(features, false).await;
            let graph: GraphDefinition = serde_json::from_value(json!({
                "graphId": "recall-plan", "entryNodeId": "done", "terminalNodeIds": ["done"],
                "nodes": [{"nodeId": "done", "kind": "guard", "effectClass": "pure", "predicate": {"op": "truthy", "value": {"source": "literal", "value": true}}}],
                "limits": {"maxReplans": 0}
            })).unwrap();
            *f.adapter.response.lock().unwrap() = serde_json::to_string(&graph).unwrap();
            let engine = GraphEngine::new(GraphStore::new(f.context.runtime.clone()), Arc::new(f.executor()))
                .with_feature_snapshot(f.features.clone())
                .with_context(f.context.clone())
                .with_planner(Arc::new(LlmGraphPlanner::new(f.router.clone()).with_context(f.context.clone())));
            let run = engine.plan_and_run("planner-recall", QUERY, json!({})).await.unwrap();
            assert_eq!((run.status, run.context.references.contains(&f.knowledge)), (GraphRunStatus::Completed, enabled));
        }
        Fixture::new(crate::features::standard_snapshot(), false).await.assert_leaf_recall(
            json!({"nodeId": "worker", "kind": "opaqueLegacy", "adapter": "agent", "config": {"kind": "agent", "prompt": QUERY}, "effectClass": "nonIdempotentWrite"}),
            false,
        ).await;
        Fixture::new(crate::features::standard_snapshot(), false).await.assert_leaf_recall(
            json!({"nodeId": "script", "kind": "opaqueLegacy", "adapter": "rhai", "config": {"script": format!("agent({}).text", serde_json::to_string(QUERY).unwrap())}, "effectClass": "nonIdempotentWrite"}),
            false,
        ).await;
    }

    #[test]
    fn failure_bounds_and_schema_validation_invariants() {
        let f = classify_failure(EffectClass::NonIdempotentWrite, "permission denied".into());
        assert!(f.effect_unknown && !f.retryable && f.code == "effect_unknown");
        let big = Value::String("x".repeat(MAX_NODE_OUTPUT_BYTES + 1));
        assert!(!bounded_output(big.clone(), EffectClass::ReadOnly).unwrap_err().effect_unknown);
        assert!(bounded_output(big, EffectClass::IdempotentWrite).unwrap_err().effect_unknown);

        let schema = json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]});
        let out_schema = json!({"type": "object", "required": ["id"]});
        let hash = tool_contract_schema_hash(&schema, &out_schema, ToolEffectContract::read_only()).unwrap();
        ensure_tool_schema_hash("s", &schema, &out_schema, ToolEffectContract::read_only(), &hash).unwrap();
        assert_eq!(ensure_tool_schema_hash("s", &schema, &out_schema, ToolEffectContract::read_only(), "stale").unwrap_err().code, "incompatible_tool");
        assert_eq!(validate_tool_output_schema("w", &out_schema, &json!({"ok": true}), EffectClass::NonIdempotentWrite).unwrap_err().code, "invalid_tool_output");
        assert_eq!(validate_tool_input_schema("r", &schema, &json!({}), &json!({"query": 7})).unwrap_err().code, "invalid_tool_input");
        assert_eq!(validate_tool_input_schema("w", &json!({}), &json!({"type": "bad"}), &json!({})).unwrap_err().code, "incompatible_tool");
    }
}
