use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::core::Agent;
use crate::agent::types::AgentConfig;
use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{ChatMessage, ChatRequest, TaskType};
use crate::memory::store::MemoryStore;
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{
    AgentKind, GraphToolInvocationContext, ToolEffectContract, ToolInvocationContext,
};
use crate::workflow::rhai_runtime::RhaiWorkflowEngine;
use crate::workflow::WorkflowStep;

use super::executor::{
    GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput, NodeExecutionRequest,
};
use super::model::{EffectClass, NodeKind};

pub(crate) const MAX_NODE_OUTPUT_BYTES: usize = 256 * 1024;
pub(crate) const MAX_NODE_INPUT_BYTES: usize = 256 * 1024;

/// Executes graph leaf nodes through MiuMiu's existing providers, tools, and
/// legacy workflow adapters. Control-flow nodes remain the responsibility of
/// [`super::engine::GraphEngine`].
pub struct RuntimeGraphExecutor {
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
    store: Arc<MemoryStore>,
    rhai: RhaiWorkflowEngine,
}

impl RuntimeGraphExecutor {
    pub fn new(
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        store: Arc<MemoryStore>,
    ) -> Self {
        let rhai = RhaiWorkflowEngine::new(store.clone(), registry.clone(), router.clone());
        Self {
            registry,
            router,
            store,
            rhai,
        }
    }

    async fn execute_tool(
        &self,
        request: &NodeExecutionRequest,
        tool_name: &str,
        expected_schema_hash: Option<&str>,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let tool = self.registry.get(tool_name).ok_or_else(|| {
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
        for permission in &tool.required_tickets {
            ensure_declared_permission(&request.node.required_permissions, permission)?;
        }
        let idempotency_key = request
            .idempotency_key
            .clone()
            .unwrap_or_else(|| request.run_id.clone());
        let context = ToolInvocationContext::new(AgentKind::Main)
            .with_run(RunContext::external(
                &request.thread_id,
                &request.run_id,
                AgentKind::Main,
            ))
            .with_graph(GraphToolInvocationContext::new(
                request.execution_id.clone(),
                idempotency_key,
                request.attempt,
            ));
        let result = self
            .registry
            .execute(tool_name, &request.input, &context)
            .await
            .map_err(|error| classify_failure(request.node.effect_class, error.to_string()))?;
        if !result.success {
            return Err(classify_failure(
                request.node.effect_class,
                result.error.unwrap_or_else(|| "tool failed".to_string()),
            ));
        }
        validate_tool_output_schema(
            tool_name,
            &tool.output_schema,
            &result.output,
            request.node.effect_class,
        )?;
        bounded_output(result.output, request.node.effect_class)
    }

    async fn execute_restricted_agent(
        &self,
        prompt: &str,
        output_schema: Option<&Value>,
        input: &Value,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let input_text = serde_json::to_string(input)
            .map_err(|error| NodeExecutionFailure::permanent("invalid_input", error.to_string()))?;
        let response = self
            .router
            .chat(ChatRequest {
                messages: vec![ChatMessage::User(format!(
                    "{prompt}\n\nInput:\n{input_text}"
                ))],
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
            .await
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
        bounded_output(output, EffectClass::Pure)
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
            let output = self
                .rhai
                .execute_script(script, name)
                .await
                .map_err(|error| classify_failure(request.node.effect_class, error.to_string()))?;
            return bounded_output(output, request.node.effect_class);
        }
        let step_value = config.get("step").unwrap_or(config).clone();
        let legacy_agent_kind = match config.get("agentKind").and_then(Value::as_str) {
            Some("subagent") => AgentKind::Subagent,
            _ => AgentKind::Main,
        };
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
                        agent_kind: legacy_agent_kind,
                        system_prompt: legacy_system_prompt.unwrap_or_default(),
                        ..Default::default()
                    },
                );
                let run_context =
                    RunContext::external(&request.thread_id, &request.run_id, legacy_agent_kind);
                agent
                    .prompt_with_context(&prompt, run_context)
                    .await
                    .map_err(|error| {
                        classify_failure(request.node.effect_class, error.to_string())
                    })?;
                let text = agent
                    .messages()
                    .await
                    .into_iter()
                    .rev()
                    .find(|message| message.role() == "assistant")
                    .map(|message| message.text_for_storage())
                    .unwrap_or_else(|| "(no output)".to_string());
                bounded_output(json!({ "text": text }), request.node.effect_class)
            }
            (
                "httpFetch",
                WorkflowStep::HttpFetch {
                    url, method, body, ..
                },
            ) => {
                ensure_declared_permission(&request.node.required_permissions, "carrier")?;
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
                bounded_output(
                    json!({
                        "status": status,
                        "body": body,
                    }),
                    request.node.effect_class,
                )
            }
            ("memorySearch", WorkflowStep::MemorySearch { query, limit, .. }) => {
                ensure_declared_permission(&request.node.required_permissions, "query")?;
                let records = self
                    .store
                    .recall_memories(
                        &query,
                        limit.unwrap_or(10),
                        Some(&crate::memory::semantic::MemoryOperationContext {
                            actor: Some("miumiu-graph".to_string()),
                            session_id: Some(request.thread_id.clone()),
                            request_id: Some(request.run_id.clone()),
                            reason: Some("graph_memory_search".to_string()),
                        }),
                    )
                    .await
                    .map_err(|error| {
                        NodeExecutionFailure::transient("memory_search", error.to_string())
                    })?
                    .memories;
                bounded_output(
                    json!(records
                        .into_iter()
                        .map(graph_memory_search_result_json)
                        .collect::<Vec<_>>()),
                    request.node.effect_class,
                )
            }
            (
                "writeMemory",
                WorkflowStep::WriteMemory {
                    content,
                    memory_kind,
                    ..
                },
            ) => {
                ensure_declared_permission(&request.node.required_permissions, "write")?;
                let event_id = self
                    .store
                    .write_memory(&content, format!("workflow:{memory_kind}"))
                    .await
                    .map_err(|error| {
                        classify_failure(request.node.effect_class, error.to_string())
                    })?;
                bounded_output(json!({ "eventId": event_id }), request.node.effect_class)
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
}

#[async_trait]
impl GraphNodeExecutor for RuntimeGraphExecutor {
    async fn execute(
        &self,
        request: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        match &request.node.kind {
            NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } => {
                self.execute_tool(&request, tool_name, tool_schema_hash.as_deref())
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
                self.execute_restricted_agent(prompt, output_schema.as_ref(), &request.input)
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
    if lower.contains("permission denied") {
        return NodeExecutionFailure::permanent("permission_denied", message);
    }
    if lower.contains("unknown tool") || lower.contains("not allowed for tool") {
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
        WorkflowStep::WriteMemory { .. } => "writeMemory",
    }
}

fn graph_memory_search_result_json(record: crate::memory::semantic::RecalledMemory) -> Value {
    json!({
        "memoryId": record.memory_id,
        "nodeId": record.node_id,
        "nodeKind": record.node_kind,
        "content": record.content,
        "summary": record.summary,
        "tier": record.tier.to_string(),
        "source": record.source,
        "score": record.score,
        "verified": record.verified,
        "provenance": record.provenance,
        "conflicts": record.conflicts,
    })
}

fn ensure_declared_permission(
    declared: &[String],
    required: &str,
) -> Result<(), NodeExecutionFailure> {
    if declared.iter().any(|permission| permission == required) {
        Ok(())
    } else {
        Err(NodeExecutionFailure::permanent(
            "permission_denied",
            format!("workflow does not declare required permission '{required}'"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::semantic::{MemorySource, RecalledMemory};
    use crate::memory::types::MemoryTier;

    #[test]
    fn memory_search_output_preserves_first_class_reliability_fields() {
        let result = graph_memory_search_result_json(RecalledMemory {
            memory_id: "memory-1".to_string(),
            node_id: "node-1".to_string(),
            node_kind: "fact".to_string(),
            content: "prefers oolong tea".to_string(),
            summary: Some("tea preference".to_string()),
            tier: MemoryTier::Middle,
            source_type: "dream".to_string(),
            source: MemorySource::Dream,
            score: 0.75,
            lexical_score: Some(0.5),
            vector_score: Some(0.7),
            provenance: vec!["episode-1".to_string()],
            conflicts: vec!["memory-2".to_string()],
            verified: false,
            reuse_count: 2,
            last_used_at_ts: Some(10),
            stability_score: 0.8,
        });

        assert_eq!(result["nodeKind"], "fact");
        assert_eq!(result["verified"], false);
        assert_eq!(result["provenance"], json!(["episode-1"]));
        assert_eq!(result["conflicts"], json!(["memory-2"]));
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
