//! "Delegate" tool: spawns a focused sub-agent to work on a subtask and
//! returns its final output. The sub-agent runs as a durable child graph.
//!
//! Cancellation: when the calling turn stops, the child graph is cancelled; a graph
//! parent also recursively cancels its child graph runs, and runtime shutdown cancels
//! every live graph run.

use crate::features::{FeatureId, ORCHESTRATION_DELEGATE};
use crate::runtime::graph::engine::{GraphEngine, GraphRunRequest};
use crate::runtime::graph::model::{
    EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRunStatus, NodeKind, RetryPolicy,
    GRAPH_SCHEMA_VERSION,
};
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

pub struct DelegateToolHandler {
    pub graph_engine: Weak<GraphEngine>,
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

        let graph = delegate_graph(&label, &task, &self.system_prompt);
        let session_id = context
            .run
            .as_ref()
            .map(|run| run.session_id.clone())
            .unwrap_or_else(|| format!("delegate:{}", uuid::Uuid::new_v4()));
        let topic_id = context.run.as_ref().and_then(|run| run.topic_id);
        // The child's history continues the turn this delegate call is recorded in.
        // A graph leaf records under its graph run, which continues its own invoking
        // run's turn; any other caller owns the turn it runs in.
        let invoking_run_id = if context.graph.is_some() {
            context.run.as_ref().and_then(|run| run.parent_run_id.clone())
        } else {
            context.run_id().map(str::to_owned)
        };
        let request = GraphRunRequest {
            context: Default::default(),
            run_id: None,
            session_id,
            topic_id,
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
            invoking_run_id,
            graph,
            inputs: json!({"task": task, "label": label}),
        };

        let child = graph_engine.create_run(request).await?;
        let child_run_id = child.run_id.clone();
        let stopped = async {
            while !context.stopped() {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        };
        let result = tokio::select! {
            biased;
            result = graph_engine.run_to_completion(&child_run_id) => result,
            _ = stopped => graph_engine.cancel(&child_run_id).await,
        };
        match result {
            Ok(run) if run.status == GraphRunStatus::Completed => {
                let output = run
                    .state
                    .pointer("/nodes/delegate/text")
                    .and_then(Value::as_str)
                    .unwrap_or("(no output)")
                    .to_string();
                Ok(json!({
                    "status": "ok",
                    "output": output,
                    "childRunId": run.run_id,
                }))
            }
            Ok(run) => {
                let error = run
                    .error
                    .unwrap_or_else(|| format!("child graph stopped with status {:?}", run.status));
                anyhow::bail!("delegated child run {} failed: {error}", run.run_id);
            }
            Err(error) => Err(error),
        }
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
                    "prompt": task,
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
        }],
        edges: Vec::new(),
        limits,
    }
}

/// Build a complete `Tool` for the delegate tool.
pub fn build_delegate_tool(
    graph_engine: Arc<GraphEngine>,
    system_prompt: String,
) -> Tool {
    let handler = DelegateToolHandler {
        graph_engine: Arc::downgrade(&graph_engine),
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
        memory_exposure: crate::tools::types::MemoryExposureContract::none(),
        distillable: false,
        handler: Arc::new(handler),
    }
}
