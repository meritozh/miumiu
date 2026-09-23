//! "Delegate" tool: spawns a focused sub-agent to work on a subtask and
//! returns its final output. Wires the `SubAgentRegistry` for lifecycle
//! tracking so the TUI right panel can show live progress.
//!
//! Abort propagation: every child graph registers a cancellation token with
//! `SubAgentRegistry`. `abort_all_turns()` and shutdown cancel that token, and
//! the delegate resolves it by cancelling the durable child graph. A graph
//! parent also recursively cancels its child graph runs.

use miumiu_contracts::features::ORCHESTRATION_DELEGATE;
use miumiu_core::FeatureId;
use plugin_agents::{SubAgentRegistry, SubAgentStatus};
use plugin_feature_workflow::WorkflowStep;
use plugin_graph::engine::{GraphEngine, GraphRunRequest};
use plugin_graph::model::{
    EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRunStatus, NodeKind, RetryPolicy,
    GRAPH_SCHEMA_VERSION,
};
use plugin_tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

pub struct DelegateToolHandler {
    pub graph_engine: Weak<GraphEngine>,
    pub sub_agents: Arc<SubAgentRegistry>,
    pub system_prompt: String,
}

#[async_trait::async_trait]
impl ToolHandler for DelegateToolHandler {
    async fn execute(
        &self,
        input: &Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let task = input
            .get("task")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if task.is_empty() {
            anyhow::bail!("delegate requires a 'task' field");
        }
        let graph_engine = self
            .graph_engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("assistant runtime is shutting down"))?;

        let label = input
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("delegate")
            .to_string();

        let handle = self
            .sub_agents
            .register(context.run_id().map(str::to_string), &label);
        handle.mark_running();
        let agent_id = handle.id().to_string();
        let graph = delegate_graph(&label, &task, &self.system_prompt);
        let thread_id = context
            .run
            .as_ref()
            .map(|run| run.thread_id.clone())
            .unwrap_or_else(|| format!("delegate:{agent_id}"));
        let request = GraphRunRequest {
            context: Default::default(),
            run_id: None,
            thread_id,
            parent_run_id: if context.graph.is_some() {
                Some(
                    context
                        .run_id()
                        .ok_or_else(|| anyhow::anyhow!("graph delegate has no parent run id"))?
                        .to_string(),
                )
            } else {
                None
            },
            parent_execution_id: context
                .graph
                .as_ref()
                .map(|graph| graph.node_execution_id.clone()),
            template: None,
            candidate_test: None,
            graph,
            inputs: json!({"task": task, "label": label}),
        };

        let child = match graph_engine.create_run(request).await {
            Ok(child) => child,
            Err(error) => {
                self.sub_agents.record_finish(
                    &agent_id,
                    SubAgentStatus::Failed,
                    Some(error.to_string()),
                );
                handle.consume();
                return Err(error);
            }
        };
        let child_run_id = child.run_id.clone();
        let cancellation = CancellationToken::new();
        self.sub_agents
            .register_graph_cancellation(&agent_id, cancellation.clone());
        let result = tokio::select! {
            biased;
            result = graph_engine.run_to_completion(&child_run_id) => result,
            _ = cancellation.cancelled() => {
                graph_engine.cancel(&child_run_id).await
            }
        };
        let response = match result {
            Ok(run) if run.status == GraphRunStatus::Completed => {
                let output = run
                    .state
                    .pointer("/nodes/delegate/text")
                    .and_then(Value::as_str)
                    .unwrap_or("(no output)")
                    .to_string();
                self.sub_agents.record_text(&agent_id, &output);
                self.sub_agents
                    .record_finish(&agent_id, SubAgentStatus::Done, None);
                json!({
                    "status": "ok",
                    "output": output,
                    "childRunId": run.run_id,
                })
            }
            Ok(run) => {
                let error = run
                    .error
                    .unwrap_or_else(|| format!("child graph stopped with status {:?}", run.status));
                let status = if run.status == GraphRunStatus::Cancelled {
                    SubAgentStatus::Aborted
                } else {
                    SubAgentStatus::Failed
                };
                self.sub_agents
                    .record_finish(&agent_id, status, Some(error.clone()));
                handle.consume();
                anyhow::bail!("delegated child run {} failed: {error}", run.run_id);
            }
            Err(error) => {
                self.sub_agents.record_finish(
                    &agent_id,
                    SubAgentStatus::Failed,
                    Some(error.to_string()),
                );
                handle.consume();
                return Err(error);
            }
        };

        handle.consume();
        Ok(response)
    }
}

fn delegate_graph(label: &str, task: &str, system_prompt: &str) -> GraphDefinition {
    let limits = GraphLimits {
        max_replans: 0,
        ..GraphLimits::default()
    };
    GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: format!("delegate:{label}"),
        entry_node_id: "delegate".to_string(),
        terminal_node_ids: vec!["delegate".to_string()],
        nodes: vec![GraphNode {
            node_id: "delegate".to_string(),
            kind: NodeKind::OpaqueLegacy {
                adapter: "agent".to_string(),
                config: json!({
                    "step": WorkflowStep::Agent {
                        id: Some("delegate".to_string()),
                        prompt: task.to_string(),
                    },
                    "systemPrompt": format!(
                        "{system_prompt}\n\nYou are a focused sub-agent working on one task. \
                         Complete it and return the final result. Do not delegate."
                    ),
                }),
            },
            effect_class: EffectClass::NonIdempotentWrite,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            postcondition: None,
        }],
        edges: Vec::new(),
        limits,
    }
}

/// Build a complete `Tool` for the delegate tool.
pub fn build_delegate_tool(
    graph_engine: Arc<GraphEngine>,
    sub_agents: Arc<SubAgentRegistry>,
    system_prompt: String,
) -> Tool {
    let handler = DelegateToolHandler {
        graph_engine: Arc::downgrade(&graph_engine),
        sub_agents,
        system_prompt,
    };

    Tool {
        name: "delegate".into(),
        description: "Spawn a focused sub-agent to work on a subtask. \
            Use this for parallel research, code exploration, or when you \
            need a second opinion. The sub-agent has access to the same tools."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "The specific task for the sub-agent to perform"
                },
                "label": {
                    "type": "string",
                    "description": "Short label for tracking (e.g. 'research', 'code-review')"
                }
            },
            "required": ["task"]
        }),
        output_schema: json!({
            "type": "object",
            "properties": {
                "status": { "const": "ok" },
                "output": { "type": "string" },
                "childRunId": { "type": "string" }
            },
            "required": ["status", "output", "childRunId"]
        }),
        feature: FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid"),
        effect: ToolEffectContract::non_idempotent_write(),
        memory_exposure: plugin_tools::types::MemoryExposureContract::none(),
        handler: Arc::new(handler),
    }
}

// ---------------------------------------------------------------------------
// Nucleus plugin (migrated from root `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin};

use miumiu_core::FeatureScopeId;

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Nucleus plugin registering the `delegate` tool into the tool registry and
/// republishing the graph tool snapshot.
pub struct DelegateFeaturePlugin;

#[async_trait::async_trait]
impl Plugin for DelegateFeaturePlugin {
    fn name(&self) -> &str {
        "miumiu.feature.delegate"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_tools::TOOLS.name().to_string(),
                plugin_agents::SUBAGENTS.name().to_string(),
                plugin_graph::GRAPH_RUNTIME.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let tools = ctx.service_key(plugin_tools::TOOLS)?;
        let subagents = ctx.service_key(plugin_agents::SUBAGENTS)?;
        let graph = ctx.service_key(plugin_graph::GRAPH_RUNTIME)?;
        let tool = build_delegate_tool(
            graph.engine.clone(),
            subagents,
            plugin_prompts::configured_system_prompt(&config.standing_orders),
        );
        debug_assert_eq!(
            tool.feature,
            FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid")
        );
        let registration = tools
            .register_scoped(FeatureScopeId::new(ctx.scope()), tool)
            .map_err(|error| apply_error(self.name(), error))?;
        let features = config
            .agents
            .default_snapshot()
            .map_err(|error| apply_error(self.name(), error))?;
        graph
            .engine
            .set_tool_snapshot(
                tools.generation(),
                plugin_graph::graph_plugin::tool_contracts(&tools, &features)?,
            )
            .await;
        ctx.effect_fn(move || async move {
            drop(registration);
        });
        Ok(())
    }
}
