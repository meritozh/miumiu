use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::core::Agent;
use crate::agent::types::{AgentConfig, AgentEvent, AgentRunBudget};
use crate::features::{FeatureScopeId, FeatureSnapshot, KNOWLEDGE_MEMORY};
use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{
    AssistantMessage, ChatContentPart, ChatMessage, ChatRequest, StopReason, TaskType,
};
use crate::runtime::context::ContextCoordinator;
use crate::runtime::conversation::{ConversationStatus, ConversationTurnRecord};
use crate::runtime::execution::ExecutionHandle;
use crate::runtime::run::{RunContext, RunKind};
use crate::tools::registry::{ToolRegistry, ToolSetSnapshot};
use crate::tools::types::{
    GraphToolInvocationContext, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext,
    ToolOutcome, ToolResult,
};
use mmdb::context::{HistoryKind, RecordPin, ToolOutcome as SavedToolOutcome};

use super::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use super::model::{EffectClass, NodeKind};
use super::planner::ToolContract;

#[cfg(feature = "feature-work")]
mod work;
#[cfg(feature = "feature-work")]
pub(crate) use work::WorkNodeExecutor;
pub(crate) const MAX_NODE_OUTPUT_BYTES: usize = 256 * 1024;

pub struct RuntimeGraphExecutor {
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
    context: Option<Arc<ContextCoordinator>>,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    worker_feature_snapshot: Arc<FeatureSnapshot>,
    /// The system prompt its agent nodes run under: they carry only their
    /// task, and the instructions belong to whoever runs them.
    agent_instructions: String,
}

impl RuntimeGraphExecutor {
    pub fn new(
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
        agent_instructions: String,
    ) -> Self {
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
            context: None,
            feature_scope,
            feature_snapshot,
            worker_feature_snapshot,
            agent_instructions,
        }
    }

    pub fn with_context(mut self, context: Arc<ContextCoordinator>) -> Self {
        self.context = Some(context);
        self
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
        let run = graph_history_run(request, &self.feature_snapshot);
        let task_type = TaskType::General;
        let memories = match self
            .context
            .as_ref()
            .filter(|_| self.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY))
        {
            Some(context) => context
                .memory_prefix(prompt, self.router.registry().route_trusted(task_type))
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_read", error.to_string()))?,
            None => None,
        };
        // History keeps the request without the memories put ahead of it.
        let recorded = format!("{prompt}\n\nInput:\n{input_text}");
        if let Some(context) = &self.context {
            context
                .append(
                    &run,
                    format!("{}:model:input", request.execution_id),
                    HistoryKind::Notice,
                    json!({ "model_request": [ChatMessage::User(recorded.clone())], "output_schema": output_schema }),
                )
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_write", error.to_string()))?;
        }
        let text = match memories {
            Some(memories) => format!("{recorded}\n\n{memories}"),
            None => recorded,
        };
        let result = self
            .router
            .chat(ChatRequest {
                messages: vec![ChatMessage::User(text)],
                task_type,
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
                .append(
                    &run,
                    format!("{}:model:result", request.execution_id),
                    HistoryKind::Notice,
                    payload,
                )
                .await
                .map_err(|error| NodeExecutionFailure::permanent("context_write", error.to_string()))?;
        }
        let response =
            result.map_err(|error| NodeExecutionFailure::transient("llm_error", error.to_string()))?;
        let output = finish_restricted_agent_response(response, output_schema, false)?;
        Ok(NodeExecutionOutput {
            context_sources: Vec::new(),
            output,
            external_receipt_id: None,
        })
    }

    /// Runs an agent node as a sub-agent turn of its own under the graph run,
    /// with the worker features and this executor's instructions.
    async fn execute_agent(
        &self,
        request: &NodeExecutionRequest,
        prompt: &str,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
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
            system_prompt: self.agent_instructions.clone(),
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
            prompt,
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
            // Only a dispatched tool can have had an effect; a turn that failed in the
            // model before any tool ran (a provider error, a refusal) changed nothing.
            DurableTurnError::PostDispatch { error, dispatched_tools: true, .. } => {
                NodeExecutionFailure::effect_unknown("delegate_interrupted", error.to_string())
            }
            DurableTurnError::PostDispatch { error, .. } => {
                NodeExecutionFailure::permanent("delegate_before_tools", error.to_string())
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
                let leaf = ToolLeaf::check(
                    self.feature_scope,
                    &self.feature_snapshot,
                    &request,
                    tools,
                    tool_name,
                    tool_schema_hash.as_deref(),
                )?;
                leaf_output(leaf.run(&request.input, None).await)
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
            NodeKind::Agent { prompt, .. } => self.execute_agent(&request, prompt).await,
            NodeKind::Guard { .. } | NodeKind::Approval { .. } => Err(NodeExecutionFailure::permanent(
                "control_node_dispatched",
                "graph control node was incorrectly dispatched to the leaf executor",
            )),
        }
    }
}

/// A tool node checked against its tool's contract and the graph's
/// declaration, bound to the one tool it may run.
pub(crate) struct ToolLeaf {
    pub tool: Tool,
    tools: ToolSetSnapshot,
    context: ToolInvocationContext,
}

impl ToolLeaf {
    pub(crate) fn check(
        feature_scope: FeatureScopeId,
        features: &FeatureSnapshot,
        request: &NodeExecutionRequest,
        tools: &ToolSetSnapshot,
        tool_name: &str,
        expected_schema_hash: Option<&str>,
    ) -> Result<Self, NodeExecutionFailure> {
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
            .unwrap_or_else(|| graph_history_run(request, features));
        let context = ToolInvocationContext::new(feature_scope, features)
            .with_run(run)
            .with_execution(execution)
            .with_invocation_id(request.execution_id.clone())
            .with_graph(GraphToolInvocationContext::new(
                request.execution_id.clone(),
                idempotency_key,
                request.attempt,
            ));
        Ok(Self { tool, tools, context })
    }

    /// Runs the tool on `input`, with `prepared` in place of its handler
    /// when a gate pinned the target it approved.
    pub(crate) async fn run(
        &self,
        input: &Value,
        prepared: Option<&Arc<dyn ToolHandler>>,
    ) -> ToolResult {
        self.tools
            .execute_prepared(&self.tool.name, input, &self.context, prepared)
            .await
    }
}

/// What a tool leaf's result makes of its node.
pub(crate) fn leaf_output(result: ToolResult) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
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

/// The identity under which a graph run's own history is written: the graph run,
/// with the run that invoked it as its history parent, so its records continue
/// that run's conversation turn.
fn graph_history_run(request: &NodeExecutionRequest, features: &FeatureSnapshot) -> RunContext {
    let mut run = RunContext::external(&request.session_id, &request.run_id, features)
        .with_topic(request.topic_id);
    run.parent_run_id = request.invoking_run_id.clone();
    run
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
        let run = graph_history_run(&request, &self.feature_snapshot);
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
    // Personal memories go only where the agent's own route may take session
    // content; a durable turn runs no harness profile, so nothing pins its model.
    let personal_trusted = router.agent_route_trusted(config.execution.is_some(), None);
    let agent = Agent::new(router, registry, config);
    let mut rx = agent.subscribe();
    let mut context_sources = Vec::new();
    let mut delta_text = String::new();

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
            let begun = context
                .begin_turn(
                    run.clone(),
                    parts.clone(),
                    ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Subagent, prompt),
                    None,
                )
                .await;
            let turn = match begun {
                Ok(turn) => turn,
                Err(error) => {
                    close_failed_turn(context, &run, &error).await;
                    return Err(DurableTurnError::Preflight(error));
                }
            };
            let prepared = async {
                turn.add_context_sources(vec![turn.user.pin.clone()]).await?;
                let mut prefixes = Vec::new();
                if recall_memory {
                    if let Some(memories) = context.memory_prefix(prompt, personal_trusted).await? {
                        prefixes.push(ChatContentPart::text(memories));
                    }
                }
                anyhow::Ok(prefixes)
            }
            .await;
            let prefixes = match prepared {
                Ok(prefixes) => prefixes,
                Err(error) => {
                    close_failed_turn(context, &run, &error).await;
                    return Err(DurableTurnError::Preflight(error));
                }
            };
            Some((context, turn, run, parts, prefixes))
        }
        DurableTurnMode::WorkChild { context, lease, sources } => {
            let parts = vec![ChatContentPart::text(prompt)];
            let turn = match context.begin_work_child(lease, prompt, sources).await {
                Ok(turn) => turn,
                Err(error) => {
                    close_failed_turn(context, lease.run(), &error).await;
                    return Err(DurableTurnError::Preflight(error));
                }
            };
            Some((context, turn, lease.run().clone(), parts, Vec::new()))
        }
    };

    if let Some((context, turn, run, parts, prefixes)) = durable_setup {
        if let Err(error) = agent
            .prompt_turn(crate::agent::core::TurnInput {
                canonical_parts: parts,
                ephemeral_prefixes: prefixes,
                run_context: Some(run.clone()),
                context: Some(turn.clone()),
                ..Default::default()
            })
            .await
        {
            close_failed_turn(context, &run, &error).await;
            return Err(DurableTurnError::PostDispatch {
                error,
                dispatched_tools: turn.has_dispatched_tools().await,
                projection: false,
            });
        }
        context_sources = turn.context_sources().await;
        let (completed, terminal) = turn.projected_turn().await;
        let usage = match terminal {
            Some(crate::runtime::conversation::ConversationEvent::TurnCompleted { usage, .. }) => usage,
            _ => None,
        };
        let recorded = async {
            let outcome = crate::runtime::context::turn_outcome(
                ConversationStatus::Completed,
                None,
                usage.as_ref(),
                completed.elapsed_ms,
            )?;
            context.close_turn(&run, outcome, None).await
        }
        .await;
        recorded.map_err(|error| DurableTurnError::PostDispatch {
            error,
            dispatched_tools: false,
            projection: true,
        })?;
    }

    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::TextDelta { delta } => delta_text.push_str(&delta),
            AgentEvent::Done { .. } | AgentEvent::Error { .. } => break,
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
    })
}

/// Ends a child run's turn after its agent loop stopped with `error`. Reporting
/// that error matters more than this write; if the write fails as well, startup
/// recovery closes the turn as interrupted.
async fn close_failed_turn(context: &ContextCoordinator, run: &RunContext, error: &anyhow::Error) {
    let closed = async {
        let outcome = crate::runtime::context::turn_outcome(
            ConversationStatus::Failed,
            Some(&error.to_string()),
            None,
            None,
        )?;
        context.close_turn(run, outcome, None).await
    }
    .await;
    if let Err(close) = closed {
        tracing::warn!(run_id = %run.run_id, error = %close, "child turn stays open until startup recovery");
    }
}

pub(crate) async fn record_durable_tool_start(
    context: &ContextCoordinator,
    run: &RunContext,
    idempotency_key: String,
    call_id: &str,
    tool_name: &str,
    arguments: &Value,
    effect_contract: ToolEffectContract,
) -> Result<(), (&'static str, anyhow::Error)> {
    let encoded = serde_json::to_value(AgentEvent::ToolStart {
        tool_call_id: call_id.to_owned(),
        tool_name: tool_name.to_owned(),
        arguments: arguments.clone(),
        effect_contract,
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
        .map(|_| ())
        .map_err(|e| ("context_write", e))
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
        result: result_str,
        success,
        outcome,
        error,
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
        .map(|_| ())
        .map_err(|e| ("context_write", e))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::llm::registry::{Registry, RoutedModel};
    use crate::llm::types::{LlmConfig, ModelInfo, ProviderId};
    use crate::runtime::store::RuntimeStore;
    use mmdb::context::{ContextError, HistoryKind, MemoryBody, MemoryClass, MemoryInput, MemoryOrigin};
    use mmdb::{Actor, Database, OperationId};
    use miumiu_contracts::model::{ModelClient, ModelError, ModelRequest, ModelResponse, ModelStream};
    use std::sync::Mutex;

    const QUERY: &str = "zircon_project deployment constraint";
    const KNOWLEDGE: &str = "RECALLED_KNOWLEDGE_ONLY_7309";
    const PERSONAL: &str = "PERSONAL_MEMORY_ONLY_4417";
    const ANSWER: &str = "retained model original";

    /// Records every model request and answers it; `fail_agent` rejects the streamed
    /// (agent) requests only.
    struct CapturingModel {
        requests: Mutex<Vec<Value>>,
        fail_agent: std::sync::atomic::AtomicBool,
    }

    impl CapturingModel {
        fn answer(&self, request: &ModelRequest) -> MockModel {
            self.requests.lock().unwrap().push(serde_json::to_value(request).unwrap());
            MockModel::from_stream_turns([vec![
                MockStreamEvent::text(ANSWER),
                MockStreamEvent::final_response_with_default_usage(),
            ]])
        }
    }

    #[async_trait]
    impl ModelClient for CapturingModel {
        fn model_id(&self) -> &str {
            "capture"
        }

        async fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelError> {
            self.answer(&request).complete(request).await
        }

        async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ModelError> {
            let model = self.answer(&request);
            if self.fail_agent.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(ModelError::Http { status: 400, message: "bad request".into(), retry_after_ms: None });
            }
            model.stream(request).await
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        context: Arc<ContextCoordinator>,
        registry: Arc<ToolRegistry>,
        features: Arc<FeatureSnapshot>,
        router: Arc<LlmRouter>,
        model: Arc<CapturingModel>,
        knowledge: RecordPin,
        _reg_tool: Option<crate::tools::registry::ToolRegistration>,
    }

    impl Fixture {
        async fn new(features: FeatureSnapshot, register_context_tool: bool) -> Self {
            Self::routed(features, register_context_tool, "openai").await
        }

        /// A fixture whose `chat` route goes to `chat_provider`; `general`
        /// always goes to the capturing OpenAI model.
        async fn routed(features: FeatureSnapshot, register_context_tool: bool, chat_provider: &str) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let database = Arc::new(Database::create(temp.path().join("context")).unwrap());
            let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
            let context = ContextCoordinator::new(database, runtime).unwrap();
            let registry = Arc::new(ToolRegistry::new());
            let _reg_tool = register_context_tool.then(|| registry.register_scoped(FeatureScopeId::GLOBAL, context.tool()).unwrap());

            let knowledge = remember(&context, MemoryClass::Knowledge, &format!("{QUERY}: {KNOWLEDGE}"));
            remember(&context, MemoryClass::Personal, PERSONAL);

            let config: LlmConfig = serde_json::from_value(json!({
                "providers": {"openai": {"apiKey": "test-only"}},
                "routing": {"chat": {"provider": chat_provider, "model": "capture"}, "general": {"provider": "openai", "model": "capture"}}
            })).unwrap();
            let models = ["openai", "anthropic"].map(|provider| -> ModelInfo {
                serde_json::from_value(json!({
                    "id": "capture", "provider": provider, "name": "Capture",
                    "limit": {"context": 100000, "output": 4096},
                    "capabilities": {"tools": true, "reasoning": false, "attachment": false, "modalities": {"input": ["text"], "output": ["text"]}}
                })).unwrap()
            });
            let capture = Arc::new(CapturingModel { requests: Mutex::new(Vec::new()), fail_agent: Default::default() });
            let connect = capture.clone();
            let provider: crate::llm::providers::ConnectModel = Arc::new(move |_: &RoutedModel, _: &str| Ok(connect.clone() as Arc<dyn ModelClient>));
            let router = Arc::new(LlmRouter::new(Arc::new(Registry::build(models.to_vec(), &config).unwrap()), [(ProviderId::OpenAi, provider)]));
            Self { _temp: temp, context, registry, features: Arc::new(features), router, model: capture, knowledge, _reg_tool }
        }

        fn executor(&self) -> RuntimeGraphExecutor {
            RuntimeGraphExecutor::new(
                self.registry.clone(),
                self.router.clone(),
                FeatureScopeId::GLOBAL,
                self.features.clone(),
                crate::tools::implementations::delegate_tool::sub_agent_instructions("test"),
            )
                .with_context(self.context.clone())
        }

        /// Opens a chat turn for a graph to continue, as a delegate call would.
        async fn invoking_turn(&self, session: &str) -> RunContext {
            let run = RunContext::chat(session, &self.features);
            self.context
                .append_marked(&run, mmdb::context::TurnMark::Open { kind: mmdb::context::TurnKind::Chat }, format!("{}:open", run.run_id), HistoryKind::Notice, json!({"task": "invoke"}), Vec::new())
                .await
                .unwrap();
            run
        }

        /// Runs one leaf and checks which memories its model request carried,
        /// and that neither reached history or the leaf's sources.
        async fn assert_leaf_recall(&self, node: Value, knowledge: bool, personal: bool) {
            let invoking = self.invoking_turn("recall-session").await;
            let output = self.executor().execute(NodeExecutionRequest {
                execution_id: "recall-run:node".into(), run_id: "recall-run".into(), invoking_run_id: Some(invoking.run_id), session_id: "recall-session".into(), topic_id: None,
                plan_revision: 1, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
                input: json!({}), attempt: 1, idempotency_key: None,
            }).await.unwrap();
            let requests = self.model.requests.lock().unwrap().clone();
            let sent = requests[0].to_string();
            assert_eq!((requests.len(), sent.contains(KNOWLEDGE), sent.contains(PERSONAL)), (1, knowledge, personal));
            assert!(!output.context_sources.contains(&self.knowledge));
            let history = self.context.history("recall-session", 0, 100).await.unwrap();
            let originals = history.entries.iter().filter_map(|h| futures::executor::block_on(self.context.read_json(h)).ok()).map(|v| v.to_string()).collect::<String>();
            assert!(originals.contains(QUERY) && originals.contains(ANSWER));
            assert!(!originals.contains(KNOWLEDGE) && !originals.contains(PERSONAL), "memories stay out of history");
        }
    }

    fn remember(context: &ContextCoordinator, class: MemoryClass, text: &str) -> RecordPin {
        let owner = context.database.context(context.access(None, Actor::User)).unwrap();
        let body = MemoryBody { class, text: text.into(), origin: MemoryOrigin::Owner };
        owner.save_memory(OperationId::new(), MemoryInput { body, sources: Vec::new() }).unwrap().pin
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_context_read_follows_source_purge() {
        let f = Fixture::new(crate::features::standard_snapshot(), true).await;
        let run = f.invoking_turn("graph-read-purge").await;
        let text = "private-graph-copy-完整原文;".repeat(512);
        let elsewhere = RunContext::chat("graph-read-source", &f.features);
        let source = f.context.append_once(&elsewhere, "seed".into(), HistoryKind::Notice, json!({"text": text})).await.unwrap().pin;
        let input = json!({"request":{"command": "read", "pin": source, "offset": 0, "limit": 4096}});
        let node = json!({"nodeId": "read", "kind": "tool", "toolName": "context", "effectClass": "readOnly"});
        let out = f.executor().execute(NodeExecutionRequest {
            execution_id: format!("{}:read", run.run_id), run_id: "read-graph".into(), invoking_run_id: Some(run.run_id.clone()), session_id: run.session_id.clone(), topic_id: run.topic_id,
            plan_revision: 0, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
            input, attempt: 1, idempotency_key: None,
        }).await.unwrap();
        assert!(out.context_sources.contains(&source));
        let returned = f.context.append_with_sources(&run, "ret".into(), HistoryKind::Notice, out.output, out.context_sources).await.unwrap();
        f.context.database.context(f.context.access(None, Actor::User)).unwrap().purge(OperationId::new(), source.clone()).unwrap();
        assert!(matches!(f.context.read_payload(returned.pin, 0, 4096).await.unwrap_err().downcast_ref::<ContextError>(), Some(ContextError::Unavailable(_))));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_gates_and_leaf_boundaries() {
        let reason = json!({"nodeId": "reason", "kind": "restrictedAgent", "prompt": QUERY, "allowedTools": [], "effectClass": "pure"});
        Fixture::new(crate::features::standard_snapshot(), false).await.assert_leaf_recall(reason.clone(), true, true).await;
        Fixture::new(crate::features::minimal_profile().snapshot().unwrap(), false).await.assert_leaf_recall(reason.clone(), false, false).await;
        // `general` leaves the chat provider for one nobody trusted with session
        // content: knowledge still matches, personal memories stay home.
        Fixture::routed(crate::features::standard_snapshot(), false, "anthropic").await.assert_leaf_recall(reason, true, false).await;
        Fixture::new(crate::features::standard_snapshot(), false).await.assert_leaf_recall(
            json!({"nodeId": "worker", "kind": "agent", "prompt": QUERY, "effectClass": "nonIdempotentWrite"}),
            false,
            false,
        ).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_agent_node_that_fails_before_any_tool_is_not_effect_unknown() {
        let f = Fixture::new(crate::features::standard_snapshot(), false).await;
        f.model.fail_agent.store(true, std::sync::atomic::Ordering::SeqCst);
        let node = json!({"nodeId": "worker", "kind": "agent", "prompt": QUERY, "effectClass": "nonIdempotentWrite"});
        let invoking = f.invoking_turn("fail-session").await;
        let failure = f.executor().execute(NodeExecutionRequest {
            execution_id: "fail-run:node".into(), run_id: "fail-run".into(), invoking_run_id: Some(invoking.run_id), session_id: "fail-session".into(), topic_id: None,
            plan_revision: 1, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
            input: json!({}), attempt: 1, idempotency_key: None,
        }).await.unwrap_err();
        assert_eq!((failure.code.as_str(), failure.effect_unknown, failure.effect_may_have_started), ("delegate_before_tools", false, false));
    }

    /// A chat turn's delegate call runs a child graph whose leaf records continue
    /// the chat turn, while the agent node opens its own turn under the graph.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_chat_turn_delegates_and_the_child_graph_continues_its_turn() {
        use crate::runtime::conversation::ConversationTurnRecord;
        use crate::tools::implementations::delegate_tool::DelegateToolHandler;
        use crate::tools::types::ToolHandler;
        let f = Fixture::new(crate::features::standard_snapshot(), false).await;
        let engine = Arc::new(
            super::super::engine::GraphEngine::new(
                super::super::GraphStore::new(f.context.runtime.clone()),
                Arc::new(f.executor()),
            )
            .with_context(f.context.clone()),
        );
        let run = RunContext::chat("delegate-session", &f.features);
        let record = ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Chat, "delegate it");
        let turn = f
            .context
            .begin_turn(run.clone(), vec![ChatContentPart::text("delegate it")], record, None)
            .await
            .unwrap();
        let arguments = json!({"task": QUERY});
        turn.emit(AgentEvent::ToolStart {
            tool_name: "delegate".into(),
            tool_call_id: "delegate-call".into(),
            arguments: arguments.clone(),
            effect_contract: ToolEffectContract::non_idempotent_write(),
        })
        .await
        .unwrap();
        let handler = DelegateToolHandler { graph_engine: Arc::downgrade(&engine) };
        let invocation = ToolInvocationContext::new(FeatureScopeId::GLOBAL, &f.features).with_run(run.clone());
        let output = handler.execute(&arguments, &invocation).await.unwrap();
        assert_eq!(output["output"], ANSWER);
        // The sub-agent runs under the delegate's system prompt and its own addendum.
        let systems: Vec<_> = f.model.requests.lock().unwrap().iter().map(|r| r["system"].as_str().unwrap_or_default().to_owned()).collect();
        assert_eq!(systems.len(), 1);
        assert!(systems[0].contains("test\n\nYou are a focused sub-agent working on one task."), "{}", systems[0]);
        turn.emit(AgentEvent::ToolEnd {
            tool_name: "delegate".into(),
            tool_call_id: "delegate-call".into(),
            result: output.to_string(),
            success: true,
            outcome: ToolOutcome::Succeeded,
            error: None,
        })
        .await
        .unwrap();

        let graph_id = output["childRunId"].as_str().unwrap();
        let graph = engine.store().get_run(graph_id).unwrap().unwrap().value;
        assert_eq!((graph.invoking_run_id.as_deref(), graph.parent_run_id.as_deref()), (Some(run.run_id.as_str()), None));
        let history = f.context.history(&run.session_id, 0, 100).await.unwrap().entries;
        let leaf_calls: Vec<_> = history
            .iter()
            .filter(|h| h.provenance.run.as_deref() == Some(graph_id))
            .filter(|h| matches!(h.history.as_ref().map(|e| &e.kind), Some(HistoryKind::ToolCall { .. } | HistoryKind::ToolResult { .. })))
            .collect();
        assert_eq!(leaf_calls.len(), 2);
        assert!(leaf_calls.iter().all(|h| h.provenance.parent_run.as_deref() == Some(run.run_id.as_str())));
        let agent_input = history
            .iter()
            .find(|h| h.history.as_ref().is_some_and(|e| e.kind == HistoryKind::UserMessage) && h.provenance.run.as_deref() != Some(run.run_id.as_str()))
            .expect("the agent node opens its own turn");
        assert_eq!(agent_input.provenance.parent_run.as_deref(), Some(graph_id));

        // The chat turn stayed open across the delegation and holds both its own
        // call and the graph's leaf call; the agent node's turn opened alongside it
        // and closed when its loop finished.
        use mmdb::context::{TurnMark, TurnState, TurnStatus};
        let agent_run = agent_input.provenance.run.clone().unwrap();
        assert!(matches!(f.context.turn_state(&run.session_id, &run.run_id).await.unwrap(), Some(TurnState::Open(_))));
        match f.context.turn_state(&run.session_id, &agent_run).await.unwrap() {
            Some(TurnState::Closed(summary)) => assert_eq!(summary.outcome.status, TurnStatus::Completed),
            other => panic!("agent node turn should be closed, got {other:?}"),
        }
        let (session, chat_run) = (run.session_id.clone(), run.run_id.clone());
        let calls = f
            .context
            .call(f.context.access(None, Actor::System), move |store| store.turn_calls(&session, &chat_run, None, 10))
            .await
            .unwrap();
        let mut ids: Vec<_> = calls.calls.iter().map(|c| (c.call_id.as_str(), c.result.is_some())).collect();
        ids.sort();
        let leaf = leaf_calls[0].history.as_ref().map(|e| match &e.kind {
            HistoryKind::ToolCall { call_id, .. } | HistoryKind::ToolResult { call_id, .. } => call_id.clone(),
            _ => unreachable!(),
        }).unwrap();
        let mut expected = vec![("delegate-call", true), (leaf.as_str(), true)];
        expected.sort();
        assert_eq!(ids, expected);
        assert!(leaf_calls.iter().all(|h| h.history.as_ref().unwrap().turn == TurnMark::Continue
            && h.history.as_ref().unwrap().turn_run.as_deref() == Some(run.run_id.as_str())));
    }

    #[test]
    fn failure_bounds_and_schema_validation_invariants() {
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
