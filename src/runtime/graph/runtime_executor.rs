use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::agent::types::AgentRunBudget;
use crate::features::{FeatureScopeId, FeatureSnapshot, KNOWLEDGE_MEMORY};
use crate::harness::HarnessSelection;
use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{
    AssistantMessage, ChatContentPart, ChatMessage, ChatRequest, StopReason, TaskType,
};
use crate::runtime::agent_call::{
    AgentCall, AgentCallOutcome, AgentCalls, CallNotStarted, CallParent, CallSession, CallStatus,
    ChildRequest,
};
use crate::runtime::context::{turn_outcome, ContextCoordinator};
use crate::runtime::conversation::ConversationStatus;
use crate::runtime::run::RunContext;
use miumiu_contracts::harness::{MODE_REFUSED, UNKNOWN_PROFILE};
use miumiu_contracts::permission::{CallSelection, EffectiveMode};
use crate::tools::registry::{ToolRegistry, ToolSetSnapshot};
use crate::tools::types::{
    GraphToolInvocationContext, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext,
    ToolOutcome, ToolResult,
};
use mmdb::context::{HistoryKind, RecordPin};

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
    /// How its agent nodes make their agent calls.
    calls: AgentCalls,
}

impl RuntimeGraphExecutor {
    pub fn new(
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
        agent_instructions: String,
        calls: AgentCalls,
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
            calls,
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
        let run = node_turn_run(request, &self.feature_snapshot);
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

    /// Runs an agent node as an agent call of its graph run, keyed by the
    /// node's execution: in a child session of its own, with the worker
    /// features and this executor's instructions, its task sourced from
    /// `call`, the graph's record of the call. No attempt makes the call,
    /// so it runs unattended: at auto-accept-edits at most.
    async fn execute_agent(
        &self,
        request: &NodeExecutionRequest,
        prompt: &str,
        selection: &CallSelection,
        call: Option<RecordPin>,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let parent = CallParent {
            run: graph_run(request, &self.worker_feature_snapshot),
            attempt: None,
            mode: EffectiveMode {
                runtime: crate::harness::permission::UNATTENDED,
                ..EffectiveMode::default()
            },
            features: self.worker_feature_snapshot.clone(),
            workspace: None,
            budget: AgentRunBudget {
                max_duration: request.node.timeout_ms.map(std::time::Duration::from_millis),
                ..Default::default()
            },
            stop: node_stop(),
            round: None,
        };
        let call = AgentCall {
            session: CallSession::Child(ChildRequest {
                key: request.execution_id.clone(),
                parent,
                instructions: self.agent_instructions.clone(),
                sources: call.into_iter().collect(),
            }),
            selection: HarnessSelection::from_call(selection),
            task: vec![ChatContentPart::text(prompt)],
            round: None,
        };
        Ok(NodeExecutionOutput {
            context_sources: Vec::new(),
            output: child_node_output(self.calls.call(call).await)?,
            external_receipt_id: None,
        })
    }

    /// Runs the leaf `request` dispatches; `call` is the graph's record of
    /// it, which an agent node's call depends on.
    async fn execute_leaf(
        &self,
        request: NodeExecutionRequest,
        tools: &ToolSetSnapshot,
        call: Option<RecordPin>,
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
            NodeKind::Agent { prompt, selection } => {
                self.execute_agent(&request, prompt, selection, call).await
            }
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
            .unwrap_or_else(|| node_turn_run(request, features));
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

/// What an agent call's outcome makes of the agent node that made it: its
/// answer when it completed. A child in doubt, or a call whose end cannot
/// be read, leaves its node's effect unknown, and so does a child that
/// ended without completing after it completed an effect: what it changed
/// is in its own ledger, but whether the node's task was done is for
/// whoever owns the graph to say. One that never began, or that ended
/// without completing before any effect, failed with nothing in doubt.
pub(crate) fn child_node_output(called: anyhow::Result<AgentCallOutcome>) -> Result<Value, NodeExecutionFailure> {
    let outcome = match called {
        Ok(outcome) => outcome,
        Err(error) if error.is::<CallNotStarted>() => {
            return Err(NodeExecutionFailure::permanent("child_not_started", format!("{error:#}")));
        }
        Err(error) => return Err(NodeExecutionFailure::effect_unknown("child_unknown", format!("{error:#}"))),
    };
    let ended = |how: &str| {
        let why = outcome.text.as_deref().unwrap_or("no reason given");
        format!("child run {} {how}: {why}", outcome.run)
    };
    let stopped = |code: &str, how: &str| match outcome.completed_effects {
        0 => NodeExecutionFailure::permanent(code, ended(how)),
        effects => NodeExecutionFailure::effect_unknown(code, ended(&format!("{how} after completing {effects} effect(s)"))),
    };
    match outcome.status {
        CallStatus::Completed => Ok(json!({ "text": outcome.text.as_deref().unwrap_or("(no output)") })),
        CallStatus::EffectUnknown => {
            Err(NodeExecutionFailure::effect_unknown("child_effect_unknown", ended("needs reconciliation")))
        }
        // Routing ran no harness for it, so nothing ran: the harness it
        // named is none the daemon has, or it asked for a mode it may not
        // run at (above its bound, say).
        CallStatus::Failed => match outcome.refused.as_deref() {
            Some(UNKNOWN_PROFILE) => Err(NodeExecutionFailure::permanent("unknown_harness", ended("was refused"))),
            Some(MODE_REFUSED) => Err(NodeExecutionFailure::permanent("mode_refused", ended("was refused"))),
            _ => Err(stopped("child_failed", "failed")),
        },
        CallStatus::Cancelled => Err(stopped("child_cancelled", "was cancelled")),
        CallStatus::Interrupted => Err(stopped("child_interrupted", "was interrupted")),
    }
}

/// The id of the action a Work graph's tool leaf runs as on the round
/// attempt whose gate it passes: its approval, intent and receipt go under
/// it, and a restart looks its intent up by it.
pub(crate) fn leaf_action(execution_id: &str) -> String {
    format!("leaf/{execution_id}")
}

/// The stop of the node execution running now, cancelled once the engine
/// stops waiting for it (its graph was cancelled, or it timed out): an agent
/// call the node makes stops with it.
pub(crate) fn node_stop() -> tokio_util::sync::CancellationToken {
    crate::runtime::blocking::Attempt::current().map(|attempt| attempt.stop).unwrap_or_default()
}

/// The graph run `request` belongs to, as a run: the parent of the agent
/// calls its agent nodes make.
fn graph_run(request: &NodeExecutionRequest, features: &FeatureSnapshot) -> RunContext {
    RunContext::external(&request.session_id, &request.run_id, features).with_topic(request.topic_id)
}

/// The run a node execution's own records are written under: the execution
/// itself, under its graph run. Each execution is a turn of its own in its
/// graph's session (`NodeTurn`), so a restart that cuts one off ends only
/// that turn, and the graph resumes in new ones.
fn node_turn_run(request: &NodeExecutionRequest, features: &FeatureSnapshot) -> RunContext {
    let mut run = RunContext::external(&request.session_id, &request.execution_id, features)
        .with_topic(request.topic_id);
    run.parent_run_id = Some(request.run_id.clone());
    run
}

/// Why a node execution's turn ended without its result.
const NODE_STOPPED: &str = "the graph node stopped before its result was recorded";

/// A node execution's turn in its graph's session, open from the node's
/// call to its result (`ContextCoordinator::begin_node_turn`). An execution
/// that stops before it records its result (its graph was cancelled, it
/// timed out, or the write failed) closes its turn as interrupted once
/// dropped, which settles its call's effect as unknown; should that close
/// fail too, the startup sweep closes the turn.
struct NodeTurn {
    context: Arc<ContextCoordinator>,
    run: RunContext,
    /// The turn's record of the node's call, which an agent node's call
    /// depends on.
    call: RecordPin,
    open: bool,
}

impl NodeTurn {
    /// Opens the turn of the execution `request` with its call to `name`.
    ///
    /// The open runs to its end on a task of its own, so the turn never
    /// opens without a `NodeTurn` to close it. The call's write, on a
    /// blocking thread, lands even when the engine stops waiting for the
    /// node meanwhile; the task then drops the `NodeTurn` nobody is left to
    /// take, which closes the turn.
    async fn open(
        context: Arc<ContextCoordinator>,
        run: RunContext,
        request: &NodeExecutionRequest,
        name: &str,
    ) -> anyhow::Result<Self> {
        let effect = ToolEffectContract {
            effect_class: request.node.effect_class,
            ..ToolEffectContract::default()
        };
        let (input, name) = (request.input.clone(), name.to_owned());
        let opening = tokio::spawn(crate::runtime::blocking::inherit_round(async move {
            let call = context.begin_node_turn(&run, &name, &input, effect).await?;
            anyhow::Ok(Self { context, run, call, open: true })
        }));
        opening.await?
    }

    /// Records the node's result and closes the turn with it.
    async fn close(
        mut self,
        name: &str,
        result: &Result<NodeExecutionOutput, NodeExecutionFailure>,
    ) -> anyhow::Result<()> {
        let recorded = match result {
            Ok(output) => ToolResult {
                context_sources: output.context_sources.clone(),
                success: true,
                output: output.output.clone(),
                outcome: ToolOutcome::Succeeded,
                error: None,
            },
            Err(error) => ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: Value::Null,
                outcome: if error.effect_unknown {
                    ToolOutcome::EffectUnknown
                } else if error.effect_may_have_started {
                    ToolOutcome::FailedNoEffect
                } else {
                    ToolOutcome::RejectedBeforeDispatch
                },
                error: Some(error.to_string()),
            },
        };
        self.context.end_node_turn(&self.run, name, &recorded).await?;
        self.open = false;
        Ok(())
    }
}

impl Drop for NodeTurn {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let (context, run) = (self.context.clone(), self.run.clone());
        handle.spawn(async move {
            let closed = async {
                let outcome = turn_outcome(ConversationStatus::Interrupted, Some(NODE_STOPPED), None, None)?;
                context.close_turn(&run, outcome, None).await
            };
            if let Err(error) = closed.await {
                tracing::warn!(run_id = %run.run_id, %error, "a stopped graph node's turn stays open until the next start closes it");
            }
        });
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
        let name = match &request.node.kind {
            NodeKind::Tool { tool_name, .. } => tool_name.clone(),
            _ => format!("graph:{}", request.node.node_id),
        };
        let turn = match &self.context {
            Some(context) => Some(
                NodeTurn::open(context.clone(), node_turn_run(&request, &self.feature_snapshot), &request, &name)
                    .await
                    .map_err(|error| NodeExecutionFailure::permanent("context_write", error.to_string()))?,
            ),
            None => None,
        };
        let tools = self.registry.snapshot(self.feature_scope, &self.feature_snapshot);
        let result = self.execute_leaf(request.clone(), &tools, turn.as_ref().map(|turn| turn.call.clone())).await;
        if let Some(turn) = turn {
            turn.close(&name, &result)
                .await
                .map_err(|error| post_dispatch_failure(request.node.effect_class, "context_write", error))?;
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

    /// Records every model request and answers it.
    struct CapturingModel {
        requests: Mutex<Vec<Value>>,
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
            self.answer(&request).stream(request).await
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
            let capture = Arc::new(CapturingModel { requests: Mutex::new(Vec::new()) });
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
                AgentCalls::default(),
            )
                .with_context(self.context.clone())
        }

        /// Opens a chat turn in `session`, for whatever uses a node's output.
        async fn chat_turn(&self, session: &str) -> RunContext {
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
            let output = self.executor().execute(NodeExecutionRequest {
                execution_id: "recall-run:node".into(), run_id: "recall-run".into(), session_id: "recall-session".into(), topic_id: None,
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
        let text = "private-graph-copy-完整原文;".repeat(512);
        let elsewhere = RunContext::chat("graph-read-source", &f.features);
        let source = f.context.append_once(&elsewhere, "seed".into(), HistoryKind::Notice, json!({"text": text})).await.unwrap().pin;
        let input = json!({"request":{"command": "read", "pin": source, "offset": 0, "limit": 4096}});
        let node = json!({"nodeId": "read", "kind": "tool", "toolName": "context", "effectClass": "readOnly"});
        let out = f.executor().execute(NodeExecutionRequest {
            execution_id: "read-graph:read".into(), run_id: "read-graph".into(), session_id: "graph-read-purge".into(), topic_id: None,
            plan_revision: 0, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
            input, attempt: 1, idempotency_key: None,
        }).await.unwrap();
        assert!(out.context_sources.contains(&source));
        // The node's turn has closed, so a chat turn of the session opens and keeps its output.
        let run = f.chat_turn("graph-read-purge").await;
        let returned = f.context.append_with_sources(&run, "ret".into(), HistoryKind::Notice, out.output, out.context_sources).await.unwrap();
        f.context.database.context(f.context.access(None, Actor::User)).unwrap().purge(OperationId::new(), source.clone()).unwrap();
        assert!(matches!(f.context.read_payload(returned.pin, 0, 4096).await.unwrap_err().downcast_ref::<ContextError>(), Some(ContextError::Unavailable(_))));
    }

    /// A node the engine stops waiting for while its turn is still opening
    /// (here dropped after one poll and a yield that lets the open start its
    /// write) leaves no turn open: the open runs to its end regardless, and
    /// the turn it opened, with nobody left to close it with a result, closes
    /// as interrupted under the graph run.
    #[tokio::test]
    async fn a_node_dropped_while_opening_its_turn_closes_it() {
        use futures::FutureExt;
        use mmdb::context::{TurnKind, TurnState, TurnStatus};
        let f = Fixture::new(crate::features::standard_snapshot(), true).await;
        let executor = f.executor();
        let node = json!({"nodeId": "read", "kind": "tool", "toolName": "context", "effectClass": "readOnly"});
        let mut execute = Box::pin(executor.execute(NodeExecutionRequest {
            execution_id: "cut-graph:read".into(), run_id: "cut-graph".into(), session_id: "cut-session".into(), topic_id: None,
            plan_revision: 0, tool_snapshot_digest: String::new(), node: serde_json::from_value(node).unwrap(),
            input: json!({}), attempt: 1, idempotency_key: None,
        }));
        assert!(execute.as_mut().now_or_never().is_none(), "the node is opening its turn");
        tokio::task::yield_now().await;
        drop(execute);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(TurnState::Closed(turn)) = f.context.turn_state("cut-session", "cut-graph:read").await.unwrap() {
                    break turn;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let Ok(turn) = closed.await else {
            panic!("the dropped node's turn did not close: {:?}", f.context.turn_state("cut-session", "cut-graph:read").await);
        };
        assert_eq!((turn.kind, turn.parent_run.as_deref(), turn.outcome.status), (TurnKind::Tool, Some("cut-graph"), TurnStatus::Interrupted));
        assert_eq!(f.context.open_runs("cut-session").await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn implicit_recall_gates_and_leaf_boundaries() {
        let reason = json!({"nodeId": "reason", "kind": "restrictedAgent", "prompt": QUERY, "allowedTools": [], "effectClass": "pure"});
        Fixture::new(crate::features::standard_snapshot(), false).await.assert_leaf_recall(reason.clone(), true, true).await;
        Fixture::new(crate::features::minimal_profile().snapshot().unwrap(), false).await.assert_leaf_recall(reason.clone(), false, false).await;
        // `general` leaves the chat provider for one nobody trusted with session
        // content: knowledge still matches, personal memories stay home.
        Fixture::routed(crate::features::standard_snapshot(), false, "anthropic").await.assert_leaf_recall(reason, true, false).await;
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
