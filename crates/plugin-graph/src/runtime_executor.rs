use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::rhai_runtime::RhaiWorkflowEngine;
use crate::workflow_steps::{WorkflowStep, MAX_MEMORY_RECALL_LIMIT};
use miumiu_contracts::features::{KNOWLEDGE_MEMORY, NETWORK_WEB};
use miumiu_contracts::llm::{ChatMessage, ChatRequest, TaskType};
use miumiu_core::RunContext;
use miumiu_core::{FeatureScopeId, FeatureSnapshot};
use plugin_agents::Agent;
use plugin_agents::{AgentConfig, AgentRunBudget};
use plugin_feature_memory::system::{MemoryResponse, RuntimeMemoryCommand, RuntimeMemoryHandle};
use plugin_llm::{LlmRouter, LlmRouterTrait};
use plugin_tools::types::{GraphToolInvocationContext, ToolEffectContract, ToolInvocationContext};
use plugin_tools::{ToolRegistry, ToolSetSnapshot};

use crate::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use crate::model::MAX_NODE_OUTPUT_BYTES;
use crate::model::{EffectClass, NodeKind};
use crate::planner::ToolContract;

/// Executes graph leaf nodes through MiuMiu's existing providers, tools, and
/// legacy workflow adapters. Control-flow nodes remain the responsibility of
/// [`super::engine::GraphEngine`].
pub struct RuntimeGraphExecutor {
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
    memory: RuntimeMemoryHandle,
    rhai: RhaiWorkflowEngine,
    context: Option<Arc<plugin_context::ContextCoordinator>>,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    worker_feature_snapshot: Arc<FeatureSnapshot>,
}

impl RuntimeGraphExecutor {
    pub fn new(
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        memory: RuntimeMemoryHandle,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
    ) -> Self {
        let rhai = RhaiWorkflowEngine::new(
            memory.clone(),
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
                        miumiu_contracts::features::WORKSPACE_READ,
                        miumiu_contracts::features::WORKSPACE_WRITE,
                    ],
                )
                .expect("worker features are an attenuation of the runtime profile"),
        );
        Self {
            registry,
            router,
            memory,
            rhai,
            context: None,
            feature_scope,
            feature_snapshot,
            worker_feature_snapshot,
        }
    }

    pub fn with_context(mut self, context: Arc<plugin_context::ContextCoordinator>) -> Self {
        self.rhai = self.rhai.with_context(context.clone());
        self.context = Some(context);
        self
    }

    async fn current_tool_set(&self) -> anyhow::Result<ToolSetSnapshot> {
        if let Some(context) = &self.context {
            let (snapshot, _) = context
                .model_tools(&self.registry, self.feature_scope, &self.feature_snapshot)
                .await?;
            Ok(snapshot)
        } else {
            Ok(self
                .registry
                .snapshot(self.feature_scope, &self.feature_snapshot))
        }
    }

    async fn execute_tool(
        &self,
        request: &NodeExecutionRequest,
        tools: &ToolSetSnapshot,
        tool_name: &str,
        expected_schema_hash: Option<&str>,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let actual_snapshot_digest = tool_set_snapshot_digest(tools).map_err(|error| {
            NodeExecutionFailure::permanent(
                "incompatible_tool_snapshot",
                format!("cannot identify current tool snapshot: {error}"),
            )
        })?;
        if request.tool_snapshot_digest.is_empty()
            || request.tool_snapshot_digest != actual_snapshot_digest
        {
            return Err(NodeExecutionFailure::permanent(
                "incompatible_tool_snapshot",
                format!(
                    "graph tool snapshot {} does not match current snapshot {actual_snapshot_digest}",
                    if request.tool_snapshot_digest.is_empty() {
                        "<legacy-unverifiable>"
                    } else {
                        request.tool_snapshot_digest.as_str()
                    }
                ),
            ));
        }
        let tool = tools.get(tool_name).ok_or_else(|| {
            NodeExecutionFailure::permanent(
                "incompatible_tool",
                format!("unknown tool: {tool_name}"),
            )
        })?;
        if !tool
            .effect
            .accepts_graph_declaration(request.node.effect_class)
        {
            return Err(NodeExecutionFailure::permanent(
                "effect_contract_mismatch",
                format!(
                    "graph declares {:?} for tool '{tool_name}', but the tool contract is {:?}",
                    request.node.effect_class, tool.effect.effect_class
                ),
            ));
        }
        if request.node.effect_class == EffectClass::IdempotentWrite
            && !tool.effect.supports_idempotency_key
        {
            return Err(NodeExecutionFailure::permanent(
                "incompatible_tool",
                format!(
                    "graph requires idempotency-key support for tool '{tool_name}', but the \
                     current tool contract does not provide it"
                ),
            ));
        }
        if let Some(expected_schema_hash) = expected_schema_hash {
            ensure_tool_schema_hash(
                tool_name,
                &tool.input_schema,
                &tool.output_schema,
                tool.effect,
                expected_schema_hash,
            )?;
        }
        validate_tool_input_schema(
            tool_name,
            &tool.input_schema,
            &tool.output_schema,
            &request.input,
        )?;
        let idempotency_key = request
            .idempotency_key
            .clone()
            .unwrap_or_else(|| request.execution_id.clone());
        let context = ToolInvocationContext::new(self.feature_scope, &self.feature_snapshot)
            .with_run(RunContext::external(
                &request.thread_id,
                &request.run_id,
                &self.feature_snapshot,
            ))
            .with_graph(GraphToolInvocationContext::new(
                request.execution_id.clone(),
                idempotency_key,
                request.attempt,
            ));
        let result = tools
            .execute(tool_name, &request.input, &context)
            .await
            .map_err(|error| classify_failure(request.node.effect_class, error.to_string()))?;
        if !result.success {
            let message = result.error.unwrap_or_else(|| "tool failed".to_string());
            return Err(match result.outcome {
                plugin_tools::types::ToolOutcome::RejectedBeforeDispatch => {
                    let code = if message.contains("feature scope") {
                        "feature_unavailable"
                    } else {
                        "incompatible_tool"
                    };
                    NodeExecutionFailure::permanent(code, message)
                }
                plugin_tools::types::ToolOutcome::FailedNoEffect => {
                    NodeExecutionFailure::post_dispatch_permanent("tool_failed", message)
                }
                _ => NodeExecutionFailure::effect_unknown("tool_effect_unknown", message),
            });
        }
        let mut output = unbounded_output(result.output, request.node.effect_class)?;
        output.context_sources = result.context_sources;
        Ok(output)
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
        let run = RunContext::external(&request.thread_id, &request.run_id, &self.feature_snapshot);
        let (prefix, sources) = if let Some(context) = self
            .context
            .as_ref()
            .filter(|_| self.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY))
        {
            context
                .recall_prefix_with_sources(&run, prompt.chars().take(4096).collect(), None)
                .await
                .map_err(|error| {
                    NodeExecutionFailure::permanent("context_read", error.to_string())
                })?
        } else {
            (String::new(), Vec::new())
        };
        let messages = vec![ChatMessage::User(format!(
            "{prompt}\n\nInput:\n{input_text}\n\n{prefix}"
        ))];
        if let Some(context) = &self.context {
            context
                .append_with_sources(
                    &run,
                    format!("{}:model:input", request.execution_id),
                    mmdb::context::HistoryKind::Notice,
                    json!({ "model_request": messages, "output_schema": output_schema }),
                    sources.clone(),
                )
                .await
                .map_err(|error| {
                    NodeExecutionFailure::permanent("context_write", error.to_string())
                })?;
        }
        let result = self
            .router
            .chat(ChatRequest {
                messages,
                task_type: TaskType::General,
                system_prompt: Some(
                    "You are a restricted workflow node. Do not call tools. Return only the \
                     requested result."
                        .to_string(),
                ),
                max_tokens: None,
                temperature: Some(0.0),
                tools: Vec::new(),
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
                    mmdb::context::HistoryKind::Notice,
                    payload,
                    sources.clone(),
                )
                .await
                .map_err(|error| {
                    NodeExecutionFailure::permanent("context_write", error.to_string())
                })?;
        }
        let response = result
            .map_err(|error| NodeExecutionFailure::transient("llm_error", error.to_string()))?;
        if !response.tool_calls.is_empty() {
            return Err(NodeExecutionFailure::permanent(
                "restricted_agent_tool_call",
                "restricted agent attempted a tool call",
            ));
        }
        let content = response.content.unwrap_or_default();
        let output = if let Some(schema) = output_schema {
            let parsed: Value = serde_json::from_str(&content).map_err(|error| {
                NodeExecutionFailure::permanent(
                    "invalid_agent_output",
                    format!("restricted agent did not return valid JSON: {error}"),
                )
            })?;
            validate_json_schema(schema, &parsed)?;
            parsed
        } else {
            json!({ "text": content })
        };
        let mut output = unbounded_output(output, EffectClass::Pure)?;
        output.context_sources = sources;
        Ok(output)
    }

    async fn execute_legacy(
        &self,
        request: &NodeExecutionRequest,
        adapter: &str,
        config: &Value,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        if adapter == "rhai" {
            let script = config
                .get("script")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    NodeExecutionFailure::permanent(
                        "invalid_legacy_adapter",
                        "Rhai adapter config is missing script",
                    )
                })?;
            let name = config
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("inline");
            let output = if let Some(context) = &self.context {
                let mut run = RunContext::external(
                    &request.thread_id,
                    &request.execution_id,
                    &self.feature_snapshot,
                );
                run.parent_run_id = Some(request.run_id.clone());
                self.rhai
                    .execute_script_output(script, name, context.clone(), run)
                    .await
            } else {
                self.rhai.execute_script(script, name).await.map(|value| {
                    plugin_tools::types::DerivedToolOutput {
                        value,
                        sources: Vec::new(),
                    }
                })
            }
            .map_err(|error| classify_failure(request.node.effect_class, error.to_string()))?;
            let mut result = unbounded_output(output.value, request.node.effect_class)?;
            result.context_sources = output.sources;
            return Ok(result);
        }
        let step_value = config.get("step").unwrap_or(config).clone();
        let legacy_system_prompt = config
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(str::to_string);
        let step: WorkflowStep = serde_json::from_value(step_value).map_err(|error| {
            NodeExecutionFailure::permanent(
                "invalid_legacy_adapter",
                format!("invalid legacy workflow step: {error}"),
            )
        })?;

        match (adapter, step) {
            ("agent", WorkflowStep::Agent { prompt, .. }) => {
                let agent = Agent::new(
                    self.router.clone(),
                    self.registry.clone(),
                    AgentConfig {
                        run_budget: AgentRunBudget {
                            max_duration: request
                                .node
                                .timeout_ms
                                .map(std::time::Duration::from_millis),
                            ..Default::default()
                        },
                        feature_scope: self.feature_scope,
                        feature_snapshot: self.worker_feature_snapshot.clone(),
                        system_prompt: legacy_system_prompt.unwrap_or_default(),
                        ..Default::default()
                    },
                );
                let mut run_context = RunContext::external(
                    &request.thread_id,
                    &request.execution_id,
                    &self.worker_feature_snapshot,
                );
                run_context.parent_run_id = Some(request.run_id.clone());
                let mut sources = Vec::new();
                if let Some(context) = &self.context {
                    use miumiu_contracts::llm::ChatContentPart;
                    use miumiu_storage_contracts::conversation::ConversationTurnRecord;
                    let parts = vec![ChatContentPart::Text {
                        text: prompt.clone(),
                    }];
                    let turn = context
                        .begin_turn(
                            run_context.clone(),
                            parts.clone(),
                            ConversationTurnRecord::new(
                                &request.thread_id,
                                &request.execution_id,
                                miumiu_core::RunKind::Subagent,
                                &prompt,
                            ),
                            None,
                        )
                        .await
                        .map_err(|error| {
                            NodeExecutionFailure::permanent("context_write", error.to_string())
                        })?;
                    turn.add_context_sources(vec![turn.user.pin.clone()])
                        .await
                        .map_err(|error| {
                            NodeExecutionFailure::permanent("context_budget", error.to_string())
                        })?;
                    let mut prefixes = Vec::new();
                    if self
                        .worker_feature_snapshot
                        .contains_feature_id(KNOWLEDGE_MEMORY)
                    {
                        let (prefix, selected) = context
                            .recall_prefix_with_sources(
                                &run_context,
                                prompt.chars().take(4096).collect(),
                                Some(turn.user.pin.clone()),
                            )
                            .await
                            .map_err(|error| {
                                NodeExecutionFailure::permanent("context_read", error.to_string())
                            })?;
                        turn.add_context_sources(selected).await.map_err(|error| {
                            NodeExecutionFailure::permanent("context_budget", error.to_string())
                        })?;
                        prefixes.push(ChatContentPart::text(prefix));
                    }
                    agent
                        .prompt_parts_durable(
                            parts.clone(),
                            parts,
                            prefixes,
                            run_context,
                            turn.clone(),
                        )
                        .await
                        .map_err(|error| {
                            classify_failure(request.node.effect_class, error.to_string())
                        })?;
                    sources = turn.context_sources().await;
                    let (completed, _) = turn.projected_turn().await;
                    context
                        .runtime
                        .cache_conversation_turn(&completed)
                        .map_err(|error| {
                            NodeExecutionFailure::permanent("context_projection", error.to_string())
                        })?;
                } else {
                    agent
                        .prompt_with_context(&prompt, run_context)
                        .await
                        .map_err(|error| {
                            classify_failure(request.node.effect_class, error.to_string())
                        })?;
                }
                let text = agent
                    .messages()
                    .await
                    .into_iter()
                    .rev()
                    .find(|message| message.role() == "assistant")
                    .map(|message| message.text_for_storage())
                    .unwrap_or_else(|| "(no output)".to_string());
                let mut output =
                    unbounded_output(json!({ "text": text }), request.node.effect_class)?;
                output.context_sources = sources;
                Ok(output)
            }
            (
                "httpFetch",
                WorkflowStep::HttpFetch {
                    url, method, body, ..
                },
            ) => {
                self.require_feature(NETWORK_WEB)?;
                let client = reqwest::Client::new();
                let outgoing = if method.eq_ignore_ascii_case("POST") {
                    client.post(url)
                } else {
                    client.get(url)
                };
                let outgoing = if let Some(body) = body {
                    outgoing.json(&body)
                } else {
                    outgoing
                };
                let response = outgoing.send().await.map_err(|error| {
                    classify_failure(request.node.effect_class, error.to_string())
                })?;
                let status = response.status().as_u16();
                let body = response.text().await.map_err(|error| {
                    classify_failure(request.node.effect_class, error.to_string())
                })?;
                unbounded_output(
                    json!({
                        "status": status,
                        "body": body,
                    }),
                    request.node.effect_class,
                )
            }
            ("memorySearch", WorkflowStep::MemorySearch { query, limit, .. }) => {
                self.require_feature(KNOWLEDGE_MEMORY)?;
                let limit = validate_memory_recall_limit(limit)?;
                let response = self
                    .memory
                    .execute(RuntimeMemoryCommand::Recall { query, limit })
                    .await
                    .map_err(|error| {
                        NodeExecutionFailure::transient("memory_recall", error.to_string())
                    })?;
                match response {
                    MemoryResponse::Recall { batch } => unbounded_output(
                        json!(batch
                            .citations
                            .into_iter()
                            .map(graph_memory_search_result_json)
                            .collect::<Vec<_>>()),
                        request.node.effect_class,
                    ),
                    _ => Err(NodeExecutionFailure::permanent(
                        "unexpected_memory_response",
                        "native memory recall returned an unexpected response",
                    )),
                }
            }
            (expected, actual) => Err(NodeExecutionFailure::permanent(
                "legacy_adapter_mismatch",
                format!(
                    "legacy adapter '{expected}' cannot execute '{}' step",
                    workflow_step_kind(&actual)
                ),
            )),
        }
    }

    fn require_feature(&self, feature: &str) -> Result<(), NodeExecutionFailure> {
        if self.feature_snapshot.contains_feature_id(feature) {
            Ok(())
        } else {
            Err(NodeExecutionFailure::permanent(
                "feature_unavailable",
                format!("feature `{feature}` is not available in this graph scope"),
            ))
        }
    }
}

fn tool_set_snapshot_digest(snapshot: &ToolSetSnapshot) -> anyhow::Result<String> {
    Ok(super::engine::tool_snapshot_digest(&tool_set_contracts(
        snapshot,
    )?))
}

fn tool_set_contracts(snapshot: &ToolSetSnapshot) -> anyhow::Result<Vec<ToolContract>> {
    snapshot
        .list_tools()
        .into_iter()
        .map(|tool| {
            let schema_hash =
                tool_contract_schema_hash(&tool.input_schema, &tool.output_schema, tool.effect)?;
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

fn validate_memory_recall_limit(limit: Option<usize>) -> Result<usize, NodeExecutionFailure> {
    let limit = limit.unwrap_or(10);
    if limit == 0 {
        return Err(NodeExecutionFailure::permanent(
            "invalid_memory_recall_limit",
            "memorySearch limit must be positive",
        ));
    }
    if limit > MAX_MEMORY_RECALL_LIMIT {
        return Err(NodeExecutionFailure::permanent(
            "invalid_memory_recall_limit",
            format!("memorySearch limit must not exceed {MAX_MEMORY_RECALL_LIMIT}"),
        ));
    }
    Ok(limit)
}

impl RuntimeGraphExecutor {
    async fn execute_leaf(
        &self,
        request: NodeExecutionRequest,
        tools: &ToolSetSnapshot,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        match &request.node.kind {
            NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } => {
                self.execute_tool(&request, tools, tool_name, tool_schema_hash.as_deref())
                    .await
            }
            NodeKind::RestrictedAgent {
                prompt,
                allowed_tools,
                output_schema,
            } => {
                if !allowed_tools.is_empty() {
                    return Err(NodeExecutionFailure::permanent(
                        "restricted_agent_tools_forbidden",
                        "restricted agent nodes cannot contain tools",
                    ));
                }
                self.execute_restricted_agent(
                    &request,
                    prompt,
                    output_schema.as_ref(),
                    &request.input,
                )
                .await
            }
            NodeKind::OpaqueLegacy { adapter, config } => {
                self.execute_legacy(&request, adapter, config).await
            }
            NodeKind::Guard { .. }
            | NodeKind::Approval { .. }
            | NodeKind::Expand { .. }
            | NodeKind::Join { .. }
            | NodeKind::Subgraph { .. } => Err(NodeExecutionFailure::permanent(
                "control_node_dispatched",
                "graph control node was incorrectly dispatched to the leaf executor",
            )),
        }
    }
}
#[async_trait]
impl GraphNodeExecutor for RuntimeGraphExecutor {
    async fn current_tool_contracts(&self) -> anyhow::Result<Option<Vec<ToolContract>>> {
        Ok(Some(tool_set_contracts(&self.current_tool_set().await?)?))
    }

    fn effect_identity(
        &self,
        node: &super::model::GraphNode,
        input: &Value,
    ) -> anyhow::Result<String> {
        let value = if let NodeKind::Tool { tool_name, .. } = &node.kind {
            let tool = self
                .registry
                .snapshot(self.feature_scope, &self.feature_snapshot)
                .get(tool_name)
                .ok_or_else(|| anyhow::anyhow!("tool unavailable for effect comparison"))?;
            json!({"tool":tool_name,"input":tool.handler.effect_input(input)?})
        } else {
            json!({"kind":node.kind,"input":input})
        };
        crate::binding::stable_hash(&value)
    }

    async fn execute(
        &self,
        request: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        use mmdb::context::HistoryKind;
        use plugin_agents::AgentEvent;
        use plugin_tools::types::{MemoryExposureContract, ToolOutcome};
        let run = RunContext::external(&request.thread_id, &request.run_id, &self.feature_snapshot);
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
            let event = AgentEvent::ToolStart {
                tool_call_id: call_id.clone(),
                tool_name: name.clone(),
                arguments: request.input.clone(),
                effect_contract: effect,
                memory_exposure: MemoryExposureContract::none(),
            };
            context
                .append(
                    &run,
                    format!("{call_id}:leaf:call"),
                    HistoryKind::ToolCall {
                        message_id: None,
                        call_id: call_id.clone(),
                        tool_name: name.clone(),
                    },
                    serde_json::to_value(event).map_err(|error| {
                        NodeExecutionFailure::permanent("context_encode", error.to_string())
                    })?,
                )
                .await
                .map_err(|error| {
                    NodeExecutionFailure::permanent("context_write", error.to_string())
                })?;
            context
                .runtime
                .record_tool_call_start_with_memory_exposure(
                    &run.thread_id,
                    &run.run_id,
                    &call_id,
                    &name,
                    &request.input,
                    effect,
                    MemoryExposureContract::none(),
                )
                .await
                .map_err(|error| {
                    NodeExecutionFailure::permanent("context_projection", error.to_string())
                })?;
        }
        // Keep the exact handlers and schemas used for dispatch through output
        // validation, even if registration leases change while the tool runs.
        let tools = self
            .current_tool_set()
            .await
            .map_err(|error| NodeExecutionFailure::permanent("context_read", error.to_string()));
        let result = match &tools {
            Ok(tools) => self.execute_leaf(request.clone(), tools).await,
            Err(error) => Err(error.clone()),
        };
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
            let history_outcome = match outcome {
                ToolOutcome::Succeeded => mmdb::context::ToolOutcome::Succeeded,
                ToolOutcome::EffectUnknown => mmdb::context::ToolOutcome::EffectUnknown,
                ToolOutcome::FailedNoEffect => mmdb::context::ToolOutcome::FailedNoEffect,
                ToolOutcome::RejectedBeforeDispatch => {
                    mmdb::context::ToolOutcome::RejectedBeforeDispatch
                }
            };
            let event = AgentEvent::ToolEnd {
                tool_call_id: call_id.clone(),
                tool_name: name,
                result: output.to_string(),
                success: outcome == ToolOutcome::Succeeded,
                outcome,
                error: error.clone(),
            };
            context
                .append_with_sources(
                    &run,
                    format!("{call_id}:leaf:result"),
                    HistoryKind::ToolResult {
                        call_id: call_id.clone(),
                        outcome: history_outcome,
                    },
                    serde_json::to_value(event).map_err(|error| {
                        post_dispatch_failure(
                            request.node.effect_class,
                            "context_encode",
                            error.to_string(),
                        )
                    })?,
                    result
                        .as_ref()
                        .map(|output| output.context_sources.clone())
                        .unwrap_or_default(),
                )
                .await
                .map_err(|error| {
                    post_dispatch_failure(
                        request.node.effect_class,
                        "context_write",
                        error.to_string(),
                    )
                })?;
            context
                .runtime
                .record_tool_call_end(&call_id, &output.to_string(), outcome, error.as_deref())
                .await
                .map_err(|error| {
                    post_dispatch_failure(
                        request.node.effect_class,
                        "context_projection",
                        error.to_string(),
                    )
                })?;
        }
        let output = result?;
        let tools = tools?;
        if let NodeKind::Tool { tool_name, .. } = &request.node.kind {
            if let Some(tool) = tools.get(tool_name) {
                validate_tool_output_schema(
                    tool_name,
                    &tool.output_schema,
                    &output.output,
                    request.node.effect_class,
                )?;
            }
        }
        let mut bounded = bounded_output(output.output, request.node.effect_class)?;
        bounded.context_sources = output.context_sources;
        bounded.external_receipt_id = output.external_receipt_id;
        Ok(bounded)
    }
}

fn unbounded_output(
    output: Value,
    _effect: EffectClass,
) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
    Ok(NodeExecutionOutput {
        context_sources: Vec::new(),
        output,
        external_receipt_id: None,
    })
}

fn validate_json_schema(schema: &Value, output: &Value) -> Result<(), NodeExecutionFailure> {
    let validator = jsonschema::Validator::new(schema).map_err(|error| {
        NodeExecutionFailure::permanent(
            "invalid_output_schema",
            format!("invalid restricted-agent output schema: {error}"),
        )
    })?;
    validator.validate(output).map_err(|error| {
        NodeExecutionFailure::permanent(
            "invalid_agent_output",
            format!("restricted-agent output failed schema validation: {error}"),
        )
    })
}

fn bounded_output(
    output: Value,
    effect_class: EffectClass,
) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
    let encoded = serde_json::to_vec(&output).map_err(|error| {
        post_dispatch_failure(effect_class, "invalid_output", error.to_string())
    })?;
    if encoded.len() > MAX_NODE_OUTPUT_BYTES {
        return Err(post_dispatch_failure(
            effect_class,
            "output_too_large",
            format!(
                "node output is {} bytes; maximum is {MAX_NODE_OUTPUT_BYTES}",
                encoded.len()
            ),
        ));
    }
    Ok(NodeExecutionOutput {
        context_sources: Vec::new(),
        output,
        external_receipt_id: None,
    })
}

fn post_dispatch_failure(
    effect_class: EffectClass,
    code: impl Into<String>,
    message: impl Into<String>,
) -> NodeExecutionFailure {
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
    let actual_schema_hash = tool_contract_schema_hash(input_schema, output_schema, effect)
        .map_err(|error| {
            NodeExecutionFailure::permanent(
                "incompatible_tool",
                format!("cannot hash current schema for tool '{tool_name}': {error}"),
            )
        })?;
    if actual_schema_hash == expected_schema_hash {
        Ok(())
    } else {
        Err(NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!(
                "tool schema changed for '{tool_name}': graph expects {expected_schema_hash}, \
                 current schema is {actual_schema_hash}"
            ),
        ))
    }
}

pub fn tool_contract_schema_hash(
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

fn validate_tool_output_schema(
    tool_name: &str,
    schema: &Value,
    output: &Value,
    effect_class: EffectClass,
) -> Result<(), NodeExecutionFailure> {
    let validator = jsonschema::Validator::new(schema).map_err(|error| {
        post_dispatch_failure(
            effect_class,
            "incompatible_tool",
            format!("tool '{tool_name}' has an invalid output schema: {error}"),
        )
    })?;
    validator.validate(output).map_err(|error| {
        post_dispatch_failure(
            effect_class,
            "invalid_tool_output",
            format!("tool '{tool_name}' output failed its declared schema: {error}"),
        )
    })
}

fn validate_tool_input_schema(
    tool_name: &str,
    input_schema: &Value,
    output_schema: &Value,
    input: &Value,
) -> Result<(), NodeExecutionFailure> {
    let input_validator = jsonschema::Validator::new(input_schema).map_err(|error| {
        NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!("tool '{tool_name}' has an invalid input schema: {error}"),
        )
    })?;
    // Compile the successful-result contract before dispatch so an invalid
    // schema can never be discovered only after a write may have committed.
    jsonschema::Validator::new(output_schema).map_err(|error| {
        NodeExecutionFailure::permanent(
            "incompatible_tool",
            format!("tool '{tool_name}' has an invalid output schema: {error}"),
        )
    })?;
    input_validator.validate(input).map_err(|error| {
        NodeExecutionFailure::permanent(
            "invalid_tool_input",
            format!("tool '{tool_name}' input failed its declared schema: {error}"),
        )
    })
}

fn classify_failure(effect_class: EffectClass, message: String) -> NodeExecutionFailure {
    let lower = message.to_ascii_lowercase();
    // Once registry dispatch has been entered, its string-only error channel
    // cannot prove whether a non-idempotent handler started or committed.
    // Fail closed before interpreting any error wording.
    if effect_class == EffectClass::NonIdempotentWrite {
        return NodeExecutionFailure::effect_unknown("effect_unknown", message);
    }
    if lower.contains("unknown tool") || lower.contains("not available in this feature scope") {
        return NodeExecutionFailure::permanent("incompatible_tool", message);
    }
    if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("connection")
        || lower.contains("429")
        || lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("unavailable")
        || lower.contains("temporary")
    {
        NodeExecutionFailure::transient("transient", message)
    } else {
        NodeExecutionFailure::post_dispatch_permanent("execution_failed", message)
    }
}

fn workflow_step_kind(step: &WorkflowStep) -> &'static str {
    match step {
        WorkflowStep::Tool { .. } => "tool",
        WorkflowStep::Agent { .. } => "agent",
        WorkflowStep::McpTool { .. } => "mcpTool",
        WorkflowStep::HttpFetch { .. } => "httpFetch",
        WorkflowStep::MemorySearch { .. } => "memorySearch",
    }
}

fn graph_memory_search_result_json(record: plugin_feature_memory::system::MemoryCitation) -> Value {
    json!({
        "id": plugin_feature_memory::system::record_ref_label(record.record),
        "record": record.record,
        "revision": record.revision,
        "text": record.text,
        "scope": record.scope,
        "temporal": record.temporal,
        "evidenceIds": record.evidence_ids,
        "evidence": record.evidence,
        "exactMatch": record.exact_match,
        "matchedTermCount": record.matched_term_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::LlmConfig;
    use mmdb::context::{ContextError, HistoryKind, InformationKind, ObjectInput, TypeDefinition};
    use mmdb::native_memory::{
        Actor, ClaimId, EvidenceId, MemoryDatabase, OperationId, RecordRef, Scope, TemporalFacts,
    };
    use plugin_agents::AgentEvent;
    use plugin_context::ContextCoordinator;
    use plugin_feature_memory::system::AssistantMemory;
    use plugin_llm::registry::Registry;
    use plugin_store::RuntimeStore;

    async fn assert_inspected_graph_copies_follow_source_purge(through_rhai: bool) {
        let temp = tempfile::tempdir().unwrap();
        let database =
            Arc::new(MemoryDatabase::create_context(temp.path().join("context")).unwrap());
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let memory = AssistantMemory::bootstrap(database.clone(), runtime.shared_state()).runtime;
        let context = ContextCoordinator::new(database, runtime).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let tool = context.tool();
        let mut profile = miumiu_contracts::features::standard_profile();
        if !profile
            .features
            .iter()
            .any(|entry| entry.feature == tool.feature)
        {
            profile
                .features
                .push(miumiu_contracts::features::FeatureInstance {
                    id: miumiu_contracts::features::FeatureInstanceId::new(tool.feature.as_str())
                        .unwrap(),
                    feature: tool.feature.clone(),
                    config: Value::Null,
                });
        }
        let features = Arc::new(profile.snapshot().unwrap());
        let scope = FeatureScopeId::GLOBAL;
        let _registration = registry.register_scoped(scope, tool).unwrap();
        let tool_snapshot_digest =
            tool_set_snapshot_digest(&registry.snapshot(scope, &features)).unwrap();
        let config = LlmConfig {
            providers: Default::default(),
            routing: Default::default(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let router = Arc::new(LlmRouter::new(Arc::new(
            Registry::build(Vec::new(), &config).unwrap(),
        )));
        let executor = RuntimeGraphExecutor::new(registry, router, memory, scope, features.clone())
            .with_context(context.clone());
        let run = RunContext::chat("graph-inspect-purge", &features);
        let seed_payload = json!({"task": "inspect an existing note"});
        let seed = context
            .append(
                &run,
                "seed".into(),
                HistoryKind::Notice,
                seed_payload.clone(),
            )
            .await
            .unwrap();
        let store = context
            .database
            .context(context.access(Some(&run), Actor::System))
            .unwrap();
        let type_pin = store
            .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
            .unwrap()
            .pin;
        let text = "private-graph-copy-完整原文;".repeat(2048);
        let source = store
            .save_object(
                OperationId::new(),
                ObjectInput {
                    type_pin,
                    scope: Scope::Personal,
                    properties: std::collections::BTreeMap::from([("text".into(), json!(text))]),
                    sources: vec![seed.pin.clone()],
                    information: InformationKind::Inference,
                    temporal: TemporalFacts::observed_at(1),
                },
            )
            .unwrap()
            .pin;
        let inspected = serde_json::to_value(store.read(&source).unwrap()).unwrap();
        let input = json!({"request":{"command": "inspect", "pin": source}});
        let (node, input, expected) = if through_rhai {
            // Only the generated pin enters the script; the copied text must come from context.
            let args = input.to_string().replace('{', "#{");
            let script = format!(
                r#"let inspected = tool_call("context", {args}); #{{copied: inspected.body.value.text}}"#
            );
            (
                json!({"nodeId": "script", "kind": "opaqueLegacy", "adapter": "rhai",
                "config": {"script": script}, "effectClass": "idempotentWrite"}),
                json!({}),
                json!({"copied": text}),
            )
        } else {
            (
                json!({"nodeId": "inspect", "kind": "tool", "toolName": "context",
                "effectClass": "idempotentWrite"}),
                input,
                inspected.clone(),
            )
        };
        let execution_id = format!("{}:inspect", run.run_id);
        let output = executor
            .execute(NodeExecutionRequest {
                execution_id: execution_id.clone(),
                run_id: run.run_id.clone(),
                thread_id: run.thread_id.clone(),
                plan_revision: 0,
                tool_snapshot_digest,
                node: serde_json::from_value(node).unwrap(),
                input,
                attempt: 1,
                idempotency_key: None,
            })
            .await
            .unwrap();
        assert_eq!(output.output, expected);

        let originals = context.history(&run.thread_id, 0, 100).await.unwrap();
        assert!(originals.next_sequence.is_none());
        let results = originals
            .entries
            .iter()
            .filter(|header| {
                matches!(
                    header.history.as_ref().map(|entry| &entry.kind),
                    Some(HistoryKind::ToolResult { .. })
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), if through_rhai { 2 } else { 1 });
        let mut outer_count = 0;
        for header in &results {
            let event: AgentEvent =
                serde_json::from_value(context.read_json(header).await.unwrap()).unwrap();
            let AgentEvent::ToolEnd {
                tool_call_id,
                tool_name,
                result,
                success,
                outcome,
                error,
            } = event
            else {
                panic!("expected the complete tool result original");
            };
            assert!(success);
            assert_eq!(outcome, plugin_tools::types::ToolOutcome::Succeeded);
            assert!(error.is_none());
            let original: Value = serde_json::from_str(&result).unwrap();
            if tool_call_id == execution_id {
                outer_count += 1;
                assert_eq!(
                    tool_name,
                    if through_rhai {
                        "graph:script"
                    } else {
                        "context"
                    }
                );
                assert_eq!(original, expected);
            } else {
                assert_eq!(tool_name, "context");
                assert_eq!(original, inspected);
            }
        }
        assert_eq!(outer_count, 1);

        // Persist the public executor return too, so a dropped dependency at its final
        // bounded-output step cannot be hidden by correctly pinned internal originals.
        let returned = context
            .append_with_sources(
                &run,
                "returned-output".into(),
                HistoryKind::Notice,
                output.output,
                output.context_sources,
            )
            .await
            .unwrap();
        let returned_header = store.inspect_header(&returned.pin).unwrap();
        assert_eq!(context.read_json(&returned_header).await.unwrap(), expected);
        context
            .database
            .context(context.access(None, Actor::User))
            .unwrap()
            .purge(OperationId::new(), source.clone())
            .unwrap();
        for pin in std::iter::once(source)
            .chain(results.iter().map(|header| header.pin.clone()))
            .chain(std::iter::once(returned.pin))
        {
            let error = context.read_payload(pin, 0, 4096).await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<ContextError>(),
                    Some(ContextError::Unavailable(_))
                ),
                "{error:#}"
            );
        }
        let seed_page = context.read_payload(seed.pin, 0, 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&seed_page.bytes).unwrap(),
            seed_payload
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn context_inspect_graph_leaf_original_and_return_follow_source_purge() {
        assert_inspected_graph_copies_follow_source_purge(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rhai_context_inspect_inner_and_outer_graph_results_follow_source_purge() {
        assert_inspected_graph_copies_follow_source_purge(true).await;
    }

    #[test]
    fn memory_search_output_preserves_native_identity_and_evidence() {
        let claim_id = ClaimId::new();
        let evidence_id = EvidenceId::new();
        let result =
            graph_memory_search_result_json(plugin_feature_memory::system::MemoryCitation {
                record: RecordRef::Claim(claim_id),
                revision: 4,
                scope: Scope::Personal,
                temporal: TemporalFacts::observed_at(10),
                evidence_ids: vec![evidence_id],
                evidence: Vec::new(),
                text: "prefers oolong tea".to_string(),
                exact_match: true,
                matched_term_count: 3,
            });

        assert_eq!(result["id"], format!("claim:{claim_id}"));
        assert_eq!(result["revision"], 4);
        assert_eq!(result["evidenceIds"], json!([evidence_id]));
        assert_eq!(result["text"], "prefers oolong tea");
    }

    #[test]
    fn oversized_memory_recall_limit_is_a_permanent_pre_dispatch_failure() {
        assert_eq!(validate_memory_recall_limit(None).unwrap(), 10);
        assert_eq!(
            validate_memory_recall_limit(Some(MAX_MEMORY_RECALL_LIMIT)).unwrap(),
            MAX_MEMORY_RECALL_LIMIT
        );

        let failure = validate_memory_recall_limit(Some(0)).unwrap_err();
        assert_eq!(failure.code, "invalid_memory_recall_limit");
        assert!(!failure.retryable);
        assert!(!failure.effect_unknown);

        let failure = validate_memory_recall_limit(Some(MAX_MEMORY_RECALL_LIMIT + 1)).unwrap_err();
        assert_eq!(failure.code, "invalid_memory_recall_limit");
        assert!(!failure.retryable);
        assert!(!failure.effect_unknown);
    }

    #[test]
    fn non_idempotent_failure_is_never_reported_as_safely_retryable() {
        let failure = classify_failure(
            EffectClass::NonIdempotentWrite,
            "connection reset".to_string(),
        );
        assert!(failure.effect_unknown);
        assert!(!failure.retryable);

        let misleading = classify_failure(
            EffectClass::NonIdempotentWrite,
            "permission denied after remote commit".to_string(),
        );
        assert!(misleading.effect_unknown);
        assert_eq!(misleading.code, "effect_unknown");
    }

    #[test]
    fn oversized_output_is_rejected() {
        let value = Value::String("x".repeat(MAX_NODE_OUTPUT_BYTES + 1));
        let failure = bounded_output(value, EffectClass::ReadOnly).unwrap_err();
        assert_eq!(failure.code, "output_too_large");
        assert!(!failure.effect_unknown);
    }

    #[test]
    fn oversized_output_after_write_is_effect_unknown() {
        let value = Value::String("x".repeat(MAX_NODE_OUTPUT_BYTES + 1));
        let failure = bounded_output(value, EffectClass::IdempotentWrite).unwrap_err();
        assert_eq!(failure.code, "output_too_large");
        assert!(failure.effect_unknown);
        assert!(!failure.retryable);
    }

    #[test]
    fn tool_schema_drift_is_suspended_as_incompatible() {
        let schema = json!({"type": "object", "properties": {"query": {"type": "string"}}});
        let output_schema = json!({"type": "object"});
        let effect = ToolEffectContract::read_only();
        let current_hash = tool_contract_schema_hash(&schema, &output_schema, effect).unwrap();
        ensure_tool_schema_hash("search", &schema, &output_schema, effect, &current_hash).unwrap();

        let failure =
            ensure_tool_schema_hash("search", &schema, &output_schema, effect, "stale-hash")
                .unwrap_err();
        assert_eq!(failure.code, "incompatible_tool");
        assert!(!failure.retryable);
    }

    #[test]
    fn tool_contract_hash_includes_effect_capabilities() {
        let input = json!({"type": "object"});
        let output = json!({"type": "object"});
        let without_key =
            tool_contract_schema_hash(&input, &output, ToolEffectContract::idempotent_write())
                .unwrap();
        let with_key = tool_contract_schema_hash(
            &input,
            &output,
            ToolEffectContract::idempotent_write().with_idempotency_key_support(),
        )
        .unwrap();
        assert_ne!(without_key, with_key);
    }

    #[test]
    fn write_output_schema_failure_is_effect_unknown() {
        let failure = validate_tool_output_schema(
            "writer",
            &json!({"type": "object", "required": ["id"]}),
            &json!({"ok": true}),
            EffectClass::NonIdempotentWrite,
        )
        .unwrap_err();
        assert_eq!(failure.code, "invalid_tool_output");
        assert!(failure.effect_unknown);
    }

    #[test]
    fn tool_input_and_both_contract_schemas_are_preflighted() {
        let failure = validate_tool_input_schema(
            "reader",
            &json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
            &json!({"type": "object"}),
            &json!({"query": 7}),
        )
        .unwrap_err();
        assert_eq!(failure.code, "invalid_tool_input");
        assert!(!failure.effect_unknown);

        let failure = validate_tool_input_schema(
            "writer",
            &json!({"type": "object"}),
            &json!({"type": "definitely-not-a-json-schema-type"}),
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(failure.code, "incompatible_tool");
        assert!(!failure.effect_unknown);
    }
}

#[cfg(test)]
mod integration_boundaries {
    use super::*;
    use crate::model::{
        EffectReceiptStatus, GraphDefinition, GraphRunStatus, GraphSuspensionReason,
        NodeExecutionStatus,
    };
    use crate::{GraphEngine, GraphRunRequest, GraphStore, LlmGraphPlanner};
    use miumiu_contracts::llm::{AssistantMessage, LlmConfig, ModelInfo, ProviderId, StopReason};
    use mmdb::context::{
        ActionDefinition, HistoryKind, InformationKind, ObjectInput, PropertyDefinition,
        PropertyType, RecordPin, TypeDefinition,
    };
    use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope, TemporalFacts};
    use plugin_agents::AgentEvent;
    use plugin_context::{ActionArgument, ActionBinding, ContextCoordinator};
    use plugin_feature_memory::system::AssistantMemory;
    use plugin_llm::agent_loop::{AgentRunOutput, AgentRunParams, CacheStatusSummary};
    use plugin_llm::{
        LlmAdapter, LlmAdapterRegistration, LlmAdapterRegistry, Registry, RoutedModel,
    };
    use plugin_sandbox::{Sandbox, SandboxLimits};
    use plugin_store::RuntimeStore;
    use rig_core::completion::Message;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    // File tools live in the read/write feature crates; the graph fixtures
    // below want the full pre-split set, so register both sides here.
    fn register_file_tools(
        registry: &plugin_tools::ToolRegistry,
        scope: FeatureScopeId,
        sandbox: Arc<plugin_sandbox::Sandbox>,
    ) -> anyhow::Result<Vec<plugin_tools::ToolRegistration>> {
        let mut tools =
            plugin_feature_workspace_read::register_read_tools(registry, scope, sandbox.clone())?;
        tools.extend(plugin_feature_workspace_write::register_write_tools(
            registry, scope, sandbox,
        )?);
        Ok(tools)
    }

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
            ProviderId::OpenRouter
        }

        async fn chat(
            &self,
            _routed: &RoutedModel<'_>,
            _key: &str,
            request: ChatRequest,
        ) -> anyhow::Result<AssistantMessage> {
            self.requests
                .lock()
                .unwrap()
                .push(serde_json::to_value(request)?);
            Ok(AssistantMessage {
                content: Some(self.response.lock().unwrap().clone()),
                tool_calls: Vec::new(),
                stop_reason: StopReason::Stop,
            })
        }

        async fn run_agent(
            &self,
            _routed: &RoutedModel<'_>,
            _key: &str,
            params: AgentRunParams,
        ) -> anyhow::Result<AgentRunOutput> {
            self.requests.lock().unwrap().push(json!({
                "prompt": params.prompt,
                "history": params.history,
                "system": params.system_prompt,
                "memoryEnabled": params.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY)
            }));
            let answer = Message::assistant(ANSWER);
            if let Some(context) = &params.context {
                context
                    .emit(AgentEvent::TextDelta {
                        delta: ANSWER.into(),
                    })
                    .await?;
                context.finish_model(&answer).await?;
            }
            let mut history = params.history;
            history.push(params.prompt);
            history.push(answer);
            Ok(AgentRunOutput {
                history,
                stop_reason: StopReason::Stop,
                usage: Default::default(),
                model_usages: Vec::new(),
                cache_summary: CacheStatusSummary::default(),
                compaction_summary: None,
                canonical_prompt_applied: false,
            })
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        context: Arc<ContextCoordinator>,
        registry: Arc<ToolRegistry>,
        memory: RuntimeMemoryHandle,
        features: Arc<FeatureSnapshot>,
        router: Arc<LlmRouter>,
        adapter: Arc<CapturingAdapter>,
        _registration: LlmAdapterRegistration,
        knowledge: RecordPin,
    }

    impl Fixture {
        async fn new(features: FeatureSnapshot) -> Self {
            let temp = tempfile::tempdir().unwrap();
            let database =
                Arc::new(MemoryDatabase::create_context(temp.path().join("context")).unwrap());
            let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
            let memory =
                AssistantMemory::bootstrap(database.clone(), runtime.shared_state()).runtime;
            let context = ContextCoordinator::new(database, runtime).unwrap();
            let seed_run = RunContext::chat(
                "knowledge-source",
                &miumiu_contracts::features::standard_snapshot(),
            );
            let seed = context
                .append(
                    &seed_run,
                    "source".into(),
                    HistoryKind::Notice,
                    json!({"evidence": "a saved deployment constraint"}),
                )
                .await
                .unwrap();
            let native = context
                .database
                .context(context.access(Some(&seed_run), Actor::System))
                .unwrap();
            let type_pin = native
                .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
                .unwrap()
                .pin;
            let knowledge = native
                .save_object(
                    OperationId::new(),
                    ObjectInput {
                        type_pin,
                        scope: Scope::Personal,
                        properties: BTreeMap::from([(
                            "text".into(),
                            json!(format!("{QUERY}: {KNOWLEDGE}")),
                        )]),
                        sources: vec![seed.pin],
                        information: InformationKind::Observation,
                        temporal: TemporalFacts::observed_at(1),
                    },
                )
                .unwrap()
                .pin;
            drop(native);
            // Prove the negative cases have matching, readable personal knowledge.
            let recalled = context.recall(&seed_run, QUERY.into()).await.unwrap();
            assert!(recalled
                .hits
                .iter()
                .any(|hit| hit.record.header.pin == knowledge));

            let config: LlmConfig = serde_json::from_value(json!({
                "providers": {"openrouter": {"apiKey": "test-only"}},
                "routing": {
                    "chat": {"provider": "openrouter", "model": "capture"},
                    "general": {"provider": "openrouter", "model": "capture"}
                }
            }))
            .unwrap();
            let model: ModelInfo = serde_json::from_value(json!({
                "id": "capture", "provider": "openrouter", "name": "Capture",
                "limit": {"context": 100000, "output": 4096},
                "capabilities": {
                    "tools": true, "reasoning": false, "attachment": false,
                    "modalities": {"input": ["text"], "output": ["text"]}
                }
            }))
            .unwrap();
            let adapters = Arc::new(LlmAdapterRegistry::new());
            let adapter = Arc::new(CapturingAdapter {
                requests: Mutex::new(Vec::new()),
                response: Mutex::new(ANSWER.into()),
            });
            let registration = adapters.register(adapter.clone()).unwrap();
            let router = Arc::new(LlmRouter::with_adapters(
                Arc::new(Registry::build(vec![model], &config).unwrap()),
                adapters,
            ));
            Self {
                _temp: temp,
                context,
                registry: Arc::new(ToolRegistry::new()),
                memory,
                features: Arc::new(features),
                router,
                adapter,
                _registration: registration,
                knowledge,
            }
        }

        fn executor(&self) -> RuntimeGraphExecutor {
            RuntimeGraphExecutor::new(
                self.registry.clone(),
                self.router.clone(),
                self.memory.clone(),
                FeatureScopeId::GLOBAL,
                self.features.clone(),
            )
            .with_context(self.context.clone())
        }

        async fn assert_leaf_recall(&self, node: Value, recalled: bool) {
            let request = NodeExecutionRequest {
                execution_id: "recall-run:node".into(),
                run_id: "recall-run".into(),
                thread_id: "recall-session".into(),
                plan_revision: 1,
                tool_snapshot_digest: tool_set_snapshot_digest(
                    &self
                        .registry
                        .snapshot(FeatureScopeId::GLOBAL, &self.features),
                )
                .unwrap(),
                node: serde_json::from_value(node).unwrap(),
                input: json!({}),
                attempt: 1,
                idempotency_key: None,
            };
            let output = self.executor().execute(request).await.unwrap();
            let requests = self.adapter.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0].to_string().contains(KNOWLEDGE),
                recalled,
                "{requests:?}"
            );
            assert_eq!(output.context_sources.contains(&self.knowledge), recalled);
            if requests[0].get("memoryEnabled").is_some() {
                assert_eq!(requests[0]["memoryEnabled"], json!(recalled));
            }
            let history = self
                .context
                .history("recall-session", 0, 100)
                .await
                .unwrap();
            let original = history
                .entries
                .iter()
                .find(|header| {
                    header.history.as_ref().is_some_and(|history| {
                        matches!(&history.kind, HistoryKind::ToolResult { call_id, .. }
                        if call_id == "recall-run:node")
                    })
                })
                .expect("native graph tool original remains available without recall");
            let event: AgentEvent =
                serde_json::from_value(self.context.read_json(original).await.unwrap()).unwrap();
            let AgentEvent::ToolEnd {
                result, success, ..
            } = event
            else {
                panic!("expected durable graph result");
            };
            assert!(success);
            assert!(result.contains(ANSWER));
            let mut originals = String::new();
            for header in &history.entries {
                originals.push_str(&self.context.read_json(header).await.unwrap().to_string());
            }
            assert!(
                originals.contains(QUERY),
                "native model/user input was lost"
            );
            assert!(originals.contains(ANSWER), "native model output was lost");
            assert_eq!(originals.contains(KNOWLEDGE), recalled);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_restricted_agent_requires_memory_feature() {
        for enabled in [false, true] {
            let features = if enabled {
                miumiu_contracts::features::standard_snapshot()
            } else {
                miumiu_contracts::features::minimal_profile()
                    .snapshot()
                    .unwrap()
            };
            Fixture::new(features)
                .await
                .assert_leaf_recall(
                    json!({
                        "nodeId": "reason", "kind": "restrictedAgent", "prompt": QUERY,
                        "allowedTools": [], "effectClass": "pure"
                    }),
                    enabled,
                )
                .await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_legacy_agent_uses_worker_profile() {
        Fixture::new(miumiu_contracts::features::standard_snapshot()).await.assert_leaf_recall(json!({
            "nodeId": "worker", "kind": "opaqueLegacy", "adapter": "agent",
            "config": {"kind": "agent", "prompt": QUERY}, "effectClass": "nonIdempotentWrite"
        }), false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_rhai_agent_uses_child_profile() {
        Fixture::new(miumiu_contracts::features::standard_snapshot()).await.assert_leaf_recall(json!({
            "nodeId": "script", "kind": "opaqueLegacy", "adapter": "rhai",
            "config": {"script": format!("agent({}).text", serde_json::to_string(QUERY).unwrap())},
            "effectClass": "nonIdempotentWrite"
        }), false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_planner_requires_memory_feature() {
        for enabled in [false, true] {
            let features = if enabled {
                miumiu_contracts::features::standard_snapshot()
            } else {
                miumiu_contracts::features::minimal_profile()
                    .snapshot()
                    .unwrap()
            };
            let fixture = Fixture::new(features).await;
            let graph: GraphDefinition = serde_json::from_value(json!({
                "graphId": "recall-plan", "entryNodeId": "done", "terminalNodeIds": ["done"],
                "nodes": [{
                    "nodeId": "done", "kind": "guard", "effectClass": "pure",
                    "predicate": {"op": "truthy", "value": {"source": "literal", "value": true}}
                }],
                "limits": {"maxReplans": 0}
            }))
            .unwrap();
            *fixture.adapter.response.lock().unwrap() = serde_json::to_string(&graph).unwrap();
            let engine = GraphEngine::new(
                GraphStore::new(fixture.context.runtime.clone()),
                Arc::new(fixture.executor()),
            )
            .with_feature_snapshot(fixture.features.clone())
            .with_context(fixture.context.clone())
            .with_planner(Arc::new(
                LlmGraphPlanner::new(fixture.router.clone()).with_context(fixture.context.clone()),
            ));
            let run = engine
                .plan_and_run("planner-recall", QUERY, json!({}))
                .await
                .unwrap();
            assert_eq!(run.status, GraphRunStatus::Completed);
            let requests = fixture.adapter.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 1);
            assert_eq!(
                requests[0].to_string().contains(KNOWLEDGE),
                enabled,
                "{requests:?}"
            );
            assert_eq!(run.context.references.contains(&fixture.knowledge), enabled);
            let history = fixture
                .context
                .history("planner-recall", 0, 100)
                .await
                .unwrap();
            let mut has_request = false;
            let mut has_response = false;
            for header in history.entries {
                let original = fixture.context.read_json(&header).await.unwrap();
                has_request |= original.get("model_request").is_some();
                has_response |= original.get("model_response").is_some();
                if !enabled {
                    assert!(!original.to_string().contains(KNOWLEDGE));
                }
            }
            assert!(
                has_request && has_response,
                "native planner originals must remain durable"
            );
        }
    }

    async fn bind_revocable_write(fixture: &Fixture) -> (RecordPin, String) {
        let native = fixture
            .context
            .database
            .context(fixture.context.access(None, Actor::System))
            .unwrap();
        let type_pin = native
            .inspect_header(&fixture.knowledge)
            .unwrap()
            .type_pin
            .unwrap();
        let action = native
            .define_action(
                OperationId::new(),
                ActionDefinition {
                    name: "test.revocable_write".into(),
                    description: "REVOKED_BOUND_ACTION_DESCRIPTION_0821".into(),
                    scope: Scope::Personal,
                    target_type: type_pin,
                    inputs: ["path", "content"]
                        .into_iter()
                        .map(|name| {
                            (
                                name.to_owned(),
                                PropertyDefinition {
                                    value_type: PropertyType::Text,
                                    required: true,
                                },
                            )
                        })
                        .collect(),
                    preconditions: Vec::new(),
                    sources: vec![fixture.knowledge.clone()],
                },
            )
            .unwrap()
            .pin;
        drop(native);
        let name = fixture
            .context
            .bind_action(
                &fixture.registry,
                FeatureScopeId::GLOBAL,
                &fixture.features,
                ActionBinding {
                    action: action.clone(),
                    tool_name: "write".into(),
                    arguments: ["path", "content"]
                        .into_iter()
                        .map(|name| {
                            (
                                name.to_owned(),
                                ActionArgument::Input {
                                    name: name.to_owned(),
                                },
                            )
                        })
                        .collect(),
                },
            )
            .await
            .unwrap();
        (action, name)
    }

    fn tool_graph(contract: &ToolContract) -> GraphDefinition {
        serde_json::from_value(json!({
            "graphId": format!("unrelated-{}", contract.name),
            "entryNodeId": "tool", "terminalNodeIds": ["tool"],
            "nodes": [{
                "nodeId": "tool", "kind": "tool", "toolName": contract.name,
                "toolSchemaHash": contract.schema_hash, "effectClass": contract.effect_class,
                "inputBindings": [{"targetPointer": "", "value": {"source": "input", "pointer": ""}}]
            }],
            "limits": {"maxReplans": 0}
        })).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_tool_snapshot_allows_new_reads_after_action_revocation_and_blocks_old_writes() {
        for chat_refresh in [false, true] {
            let fixture = Fixture::new(miumiu_contracts::features::standard_snapshot()).await;
            let sandbox =
                Sandbox::new(fixture._temp.path().to_path_buf(), SandboxLimits::default()).unwrap();
            let _tools =
                register_file_tools(&fixture.registry, FeatureScopeId::GLOBAL, sandbox).unwrap();
            let (action, action_name) = bind_revocable_write(&fixture).await;
            let executor = Arc::new(fixture.executor());
            let original_contracts = executor.current_tool_contracts().await.unwrap().unwrap();
            assert!(original_contracts
                .iter()
                .any(|tool| tool.name == action_name));
            let read_graph = tool_graph(
                original_contracts
                    .iter()
                    .find(|tool| tool.name == "read")
                    .unwrap(),
            );
            let write_graph = tool_graph(
                original_contracts
                    .iter()
                    .find(|tool| tool.name == "write")
                    .unwrap(),
            );
            let engine = GraphEngine::new(
                GraphStore::new(fixture.context.runtime.clone()),
                executor.clone(),
            )
            .with_feature_snapshot(fixture.features.clone())
            .with_context(fixture.context.clone())
            .with_planner(Arc::new(
                LlmGraphPlanner::new(fixture.router.clone()).with_context(fixture.context.clone()),
            ));
            engine
                .set_tool_snapshot(fixture.registry.generation(), original_contracts.clone())
                .await;
            let forbidden_path = fixture._temp.path().join("old-write-must-not-run.txt");
            let mut old_request = GraphRunRequest::new(
                "before-revocation",
                write_graph,
                json!({"path": forbidden_path, "content": "must not be written"}),
            );
            old_request.context.references = vec![fixture.knowledge.clone()];
            let old = engine.create_run(old_request).await.unwrap();
            assert_eq!(
                old.tool_snapshot_digest,
                super::super::engine::tool_snapshot_digest(&original_contracts)
            );

            fixture
                .context
                .database
                .context(fixture.context.access(None, Actor::User))
                .unwrap()
                .purge(OperationId::new(), action)
                .unwrap();
            if chat_refresh {
                let (tools, _) = fixture
                    .context
                    .model_tools(&fixture.registry, FeatureScopeId::GLOBAL, &fixture.features)
                    .await
                    .unwrap();
                assert!(tools.get(&action_name).is_none());
            }
            let readable_path = fixture._temp.path().join("readable.txt");
            std::fs::write(&readable_path, "unrelated file is still readable").unwrap();
            let new = engine
                .run(GraphRunRequest::new(
                    "after-revocation",
                    read_graph.clone(),
                    json!({"path": readable_path}),
                ))
                .await
                .unwrap();
            assert_eq!(new.status, GraphRunStatus::Completed, "{new:?}");
            let current_contracts = executor.current_tool_contracts().await.unwrap().unwrap();
            assert!(current_contracts
                .iter()
                .all(|tool| tool.name != action_name));
            let current_digest = super::super::engine::tool_snapshot_digest(&current_contracts);
            assert_eq!(new.tool_snapshot_digest, current_digest);
            assert_ne!(new.tool_snapshot_digest, old.tool_snapshot_digest);
            let executions = engine.store().list_node_executions(&new.run_id).unwrap();
            assert_eq!(executions.len(), 1);
            assert_eq!(executions[0].value.status, NodeExecutionStatus::Succeeded);
            assert_eq!(
                executions[0].value.output.as_ref().unwrap()["content"],
                "unrelated file is still readable"
            );
            assert!(fixture
                .registry
                .snapshot(FeatureScopeId::GLOBAL, &fixture.features)
                .get(&action_name)
                .is_none());

            *fixture.adapter.response.lock().unwrap() = serde_json::to_string(&read_graph).unwrap();
            let planned = engine
                .plan_and_run(
                    "plan-after-revocation",
                    "read the unrelated file",
                    json!({"path": readable_path}),
                )
                .await
                .unwrap();
            assert_eq!(planned.status, GraphRunStatus::Completed);
            assert_eq!(planned.tool_snapshot_digest, current_digest);
            let requests = fixture.adapter.requests.lock().unwrap().clone();
            assert_eq!(requests.len(), 1);
            let prompt = requests[0].to_string();
            assert!(!prompt.contains(&action_name));
            assert!(!prompt.contains("REVOKED_BOUND_ACTION_DESCRIPTION_0821"));

            let blocked = engine.run_to_completion(&old.run_id).await.unwrap();
            assert_eq!(blocked.status, GraphRunStatus::Suspended);
            assert_eq!(
                blocked.suspension.as_ref().unwrap().reason,
                GraphSuspensionReason::IncompatibleTool
            );
            assert_eq!(
                blocked.suspension.as_ref().unwrap().payload["code"],
                "incompatible_tool_snapshot"
            );
            assert_eq!(blocked.tool_snapshot_digest, old.tool_snapshot_digest);
            assert!(engine
                .store()
                .list_node_executions(&old.run_id)
                .unwrap()
                .is_empty());
            assert!(engine.store().list_effects(&old.run_id).unwrap().is_empty());
            assert!(!forbidden_path.exists());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_tool_snapshot_late_revocation_suspends_before_executor_file_effect() {
        struct RevokeAtExecutor {
            inner: RuntimeGraphExecutor,
            action: RecordPin,
        }

        #[async_trait]
        impl GraphNodeExecutor for RevokeAtExecutor {
            async fn current_tool_contracts(&self) -> anyhow::Result<Option<Vec<ToolContract>>> {
                self.inner.current_tool_contracts().await
            }

            fn effect_identity(
                &self,
                node: &super::super::model::GraphNode,
                input: &Value,
            ) -> anyhow::Result<String> {
                self.inner.effect_identity(node, input)
            }

            async fn execute(
                &self,
                request: NodeExecutionRequest,
            ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
                // Deterministically revoke after the engine's last snapshot check.
                let context = self.inner.context.as_ref().unwrap();
                context
                    .database
                    .context(context.access(None, Actor::User))
                    .unwrap()
                    .purge(OperationId::new(), self.action.clone())
                    .unwrap();
                let (tools, _) = context
                    .model_tools(
                        &self.inner.registry,
                        self.inner.feature_scope,
                        &self.inner.feature_snapshot,
                    )
                    .await
                    .unwrap();
                assert!(tools
                    .list_tools()
                    .iter()
                    .all(|tool| !tool.name.starts_with("action_")));
                self.inner.execute(request).await
            }
        }

        let fixture = Fixture::new(miumiu_contracts::features::standard_snapshot()).await;
        let sandbox =
            Sandbox::new(fixture._temp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        let _tools =
            register_file_tools(&fixture.registry, FeatureScopeId::GLOBAL, sandbox).unwrap();
        let (action, _) = bind_revocable_write(&fixture).await;
        let inner = fixture.executor();
        let original_contracts = inner.current_tool_contracts().await.unwrap().unwrap();
        let graph = tool_graph(
            original_contracts
                .iter()
                .find(|tool| tool.name == "write")
                .unwrap(),
        );
        let engine = GraphEngine::new(
            GraphStore::new(fixture.context.runtime.clone()),
            Arc::new(RevokeAtExecutor { inner, action }),
        )
        .with_feature_snapshot(fixture.features.clone())
        .with_context(fixture.context.clone());
        engine.set_tool_contracts(original_contracts).await;
        let path = fixture._temp.path().join("late-write-must-not-run.txt");
        let mut request = GraphRunRequest::new(
            "late-revocation",
            graph,
            json!({"path": path, "content": "forbidden"}),
        );
        request.context.references = vec![fixture.knowledge.clone()];
        let run = engine.run(request).await.unwrap();
        assert_eq!(run.status, GraphRunStatus::Suspended, "{run:?}");
        assert_eq!(
            run.suspension.as_ref().unwrap().reason,
            GraphSuspensionReason::IncompatibleTool
        );
        assert_eq!(
            run.suspension.as_ref().unwrap().payload["code"],
            "incompatible_tool_snapshot"
        );
        let executions = engine.store().list_node_executions(&run.run_id).unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].value.status, NodeExecutionStatus::Suspended);
        let effects = engine.store().list_effects(&run.run_id).unwrap();
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].value.status, EffectReceiptStatus::NotCommitted);
        assert!(!path.exists());
        let history = fixture
            .context
            .history("late-revocation", 0, 100)
            .await
            .unwrap();
        let result = history
            .entries
            .iter()
            .find(|header| {
                header.history.as_ref().is_some_and(|history| {
                    matches!(&history.kind, HistoryKind::ToolResult { call_id, .. }
                    if call_id == &executions[0].value.execution_id)
                })
            })
            .unwrap();
        let event: AgentEvent =
            serde_json::from_value(fixture.context.read_json(result).await.unwrap()).unwrap();
        let AgentEvent::ToolEnd { outcome, .. } = event else {
            panic!("expected durable rejection");
        };
        assert_eq!(
            outcome,
            plugin_tools::types::ToolOutcome::RejectedBeforeDispatch
        );
    }
}
