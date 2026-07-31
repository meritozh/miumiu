use std::collections::HashSet;

use serde_json::Value;

use super::{WorkflowDefinition, WorkflowStep};
use crate::runtime::graph::model::{
    EdgeWhen, EffectClass, GraphDefinition, GraphEdge, GraphLimits, GraphNode, NodeInputBinding,
    NodeKind, RetryPolicy, ValueBinding, GRAPH_SCHEMA_VERSION,
};
use crate::runtime::graph::validator::MAX_GRAPH_NODES;

/// Compile a legacy, ordered workflow into an equivalent linear graph.
///
/// Legacy-only steps keep their complete serialized representation as durable
/// adapter config so the graph executor can delegate them to compatibility
/// code without changing the source [`WorkflowDefinition`].
pub fn compile_workflow_definition(
    definition: &WorkflowDefinition,
) -> anyhow::Result<GraphDefinition> {
    if definition.steps.is_empty() {
        anyhow::bail!(
            "workflow '{}' has no steps and cannot be represented by a graph with an entry node",
            definition.id
        );
    }
    if definition.steps.len() > MAX_GRAPH_NODES {
        anyhow::bail!(
            "workflow '{}' has {} steps, exceeding the graph runtime ceiling of {MAX_GRAPH_NODES}",
            definition.id,
            definition.steps.len()
        );
    }

    let timeout_ms = definition
        .timeout
        .map(|seconds| {
            seconds.checked_mul(1_000).ok_or_else(|| {
                anyhow::anyhow!(
                    "workflow '{}' timeout of {seconds}s overflows graph milliseconds",
                    definition.id
                )
            })
        })
        .transpose()?;

    let mut seen_node_ids = HashSet::with_capacity(definition.steps.len());
    let mut nodes = Vec::with_capacity(definition.steps.len());
    for (index, step) in definition.steps.iter().enumerate() {
        let node_id = step.id(index);
        if !seen_node_ids.insert(node_id.clone()) {
            anyhow::bail!(
                "workflow '{}' contains duplicate step id '{node_id}'",
                definition.id
            );
        }
        nodes.push(compile_step(definition, step, node_id, timeout_ms)?);
    }

    let edges = nodes
        .windows(2)
        .enumerate()
        .map(|(index, pair)| GraphEdge {
            edge_id: format!("edge-{index}"),
            from_node_id: pair[0].node_id.clone(),
            to_node_id: pair[1].node_id.clone(),
            when: EdgeWhen::Always,
            priority: 0,
        })
        .collect();

    // Legacy definitions are fixed operator-authored workflows. A failing
    // compatibility node must not silently turn into an LLM-authored plan.
    let limits = GraphLimits {
        max_replans: 0,
        ..GraphLimits::default()
    };

    Ok(GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: definition.id.clone(),
        entry_node_id: nodes
            .first()
            .expect("empty workflows are rejected before compilation")
            .node_id
            .clone(),
        terminal_node_ids: vec![nodes
            .last()
            .expect("empty workflows are rejected before compilation")
            .node_id
            .clone()],
        nodes,
        edges,
        limits,
    })
}

fn compile_step(
    definition: &WorkflowDefinition,
    step: &WorkflowStep,
    node_id: String,
    timeout_ms: Option<u64>,
) -> anyhow::Result<GraphNode> {
    let (kind, effect_class, input_bindings) = match step {
        WorkflowStep::Tool { tool, input, .. } | WorkflowStep::McpTool { tool, input, .. } => (
            NodeKind::Tool {
                tool_name: tool.clone(),
                tool_schema_hash: None,
            },
            // A legacy definition carries no effect metadata. Treat arbitrary
            // tools conservatively because they may perform external writes.
            EffectClass::NonIdempotentWrite,
            vec![literal_root_binding(input.clone())],
        ),
        WorkflowStep::HttpFetch { method, .. } => (
            opaque_legacy("httpFetch", step)?,
            if method.eq_ignore_ascii_case("POST") {
                EffectClass::NonIdempotentWrite
            } else {
                EffectClass::ReadOnly
            },
            Vec::new(),
        ),
        WorkflowStep::MemorySearch { .. } => (
            opaque_legacy("memorySearch", step)?,
            EffectClass::ReadOnly,
            Vec::new(),
        ),
        WorkflowStep::WriteMemory { .. } => (
            opaque_legacy("writeMemory", step)?,
            EffectClass::NonIdempotentWrite,
            Vec::new(),
        ),
        WorkflowStep::Agent { .. } => (
            opaque_legacy("agent", step)?,
            // The legacy agent may invoke tools, so its effects are not known
            // to be safe to repeat.
            EffectClass::NonIdempotentWrite,
            Vec::new(),
        ),
    };

    let requested_attempts = definition.retry.max_attempts.max(1);
    let max_attempts = if effect_class.is_retry_safe() {
        requested_attempts
    } else {
        1
    };

    Ok(GraphNode {
        node_id,
        kind,
        effect_class,
        input_bindings,
        output_pointer: None,
        idempotency_key: None,
        retry_policy: RetryPolicy {
            max_attempts,
            initial_backoff_ms: 0,
            max_backoff_ms: None,
        },
        timeout_ms,
        required_permissions: definition.permissions.clone(),
        postcondition: None,
    })
}

fn opaque_legacy(adapter: &str, step: &WorkflowStep) -> anyhow::Result<NodeKind> {
    Ok(NodeKind::OpaqueLegacy {
        adapter: adapter.to_string(),
        config: serde_json::to_value(step)?,
    })
}

fn literal_root_binding(value: Value) -> NodeInputBinding {
    NodeInputBinding {
        target_pointer: String::new(),
        value: ValueBinding::Literal { value },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::workflow::RetryPolicy as WorkflowRetryPolicy;

    fn workflow(steps: Vec<WorkflowStep>) -> WorkflowDefinition {
        WorkflowDefinition {
            id: "legacy-workflow".to_string(),
            enabled: true,
            schedule: None,
            trigger: None,
            datasources: Vec::new(),
            steps,
            retry: WorkflowRetryPolicy { max_attempts: 3 },
            timeout: Some(7),
            permissions: vec!["carrier".to_string(), "query".to_string()],
            source_path: Some("/tmp/legacy-workflow.json".to_string()),
        }
    }

    fn literal_input(node: &GraphNode) -> &Value {
        assert_eq!(node.input_bindings.len(), 1);
        assert_eq!(node.input_bindings[0].target_pointer, "");
        let ValueBinding::Literal { value } = &node.input_bindings[0].value else {
            panic!("compiler must emit a literal root binding");
        };
        value
    }

    fn legacy_config(node: &GraphNode) -> &Value {
        let NodeKind::OpaqueLegacy { config, .. } = &node.kind else {
            panic!("expected an opaque legacy node");
        };
        config
    }

    #[test]
    fn compiles_steps_into_a_linear_graph_preserving_ids_and_order() {
        let definition = workflow(vec![
            WorkflowStep::Tool {
                id: Some("prepare".to_string()),
                tool: "read".to_string(),
                input: json!({ "path": "/tmp/input" }),
            },
            WorkflowStep::Agent {
                id: None,
                prompt: "Inspect the input".to_string(),
            },
            WorkflowStep::MemorySearch {
                id: Some("recall".to_string()),
                query: "input".to_string(),
                limit: Some(4),
            },
        ]);

        let graph = compile_workflow_definition(&definition).unwrap();

        assert_eq!(graph.schema_version, GRAPH_SCHEMA_VERSION);
        assert_eq!(graph.graph_id, definition.id);
        assert_eq!(graph.entry_node_id, "prepare");
        assert_eq!(graph.terminal_node_ids, ["recall"]);
        assert_eq!(
            graph
                .nodes
                .iter()
                .map(|node| node.node_id.as_str())
                .collect::<Vec<_>>(),
            ["prepare", "step-1", "recall"]
        );
        assert_eq!(graph.edges.len(), 2);
        assert_eq!(graph.edges[0].edge_id, "edge-0");
        assert_eq!(graph.edges[0].from_node_id, "prepare");
        assert_eq!(graph.edges[0].to_node_id, "step-1");
        assert_eq!(graph.edges[0].when, EdgeWhen::Always);
        assert_eq!(graph.edges[1].from_node_id, "step-1");
        assert_eq!(graph.edges[1].to_node_id, "recall");
    }

    #[test]
    fn maps_explicit_tools_and_preserves_opaque_legacy_payloads() {
        let definition = workflow(vec![
            WorkflowStep::Tool {
                id: None,
                tool: "read".to_string(),
                input: json!({ "path": "/tmp/input" }),
            },
            WorkflowStep::McpTool {
                id: None,
                tool: "mcp.weather".to_string(),
                input: json!({ "city": "Shanghai" }),
            },
            WorkflowStep::HttpFetch {
                id: None,
                url: "https://example.com".to_string(),
                method: "GET".to_string(),
                body: None,
            },
            WorkflowStep::MemorySearch {
                id: None,
                query: "graph".to_string(),
                limit: Some(5),
            },
            WorkflowStep::WriteMemory {
                id: None,
                content: "remember this".to_string(),
                memory_kind: "fact".to_string(),
            },
            WorkflowStep::Agent {
                id: None,
                prompt: "Continue".to_string(),
            },
        ]);

        let graph = compile_workflow_definition(&definition).unwrap();

        assert!(matches!(
            &graph.nodes[0].kind,
            NodeKind::Tool { tool_name, tool_schema_hash: None } if tool_name == "read"
        ));
        assert_eq!(
            literal_input(&graph.nodes[0]),
            &json!({ "path": "/tmp/input" })
        );
        assert!(matches!(
            &graph.nodes[1].kind,
            NodeKind::Tool { tool_name, tool_schema_hash: None } if tool_name == "mcp.weather"
        ));
        assert_eq!(
            literal_input(&graph.nodes[1]),
            &json!({ "city": "Shanghai" })
        );

        for (node, adapter) in
            graph.nodes[2..]
                .iter()
                .zip(["httpFetch", "memorySearch", "writeMemory", "agent"])
        {
            assert!(matches!(
                &node.kind,
                NodeKind::OpaqueLegacy { adapter: actual, .. } if actual == adapter
            ));
            assert!(node.input_bindings.is_empty());
        }
        assert_eq!(legacy_config(&graph.nodes[2])["kind"], "httpFetch");
        assert_eq!(
            legacy_config(&graph.nodes[4]),
            &json!({
                "kind": "writeMemory",
                "content": "remember this",
                "memoryKind": "fact"
            })
        );
    }

    #[test]
    fn carries_permissions_timeout_and_only_retries_safe_effects() {
        let definition = workflow(vec![
            WorkflowStep::HttpFetch {
                id: Some("get".to_string()),
                url: "https://example.com".to_string(),
                method: "GET".to_string(),
                body: None,
            },
            WorkflowStep::MemorySearch {
                id: Some("search".to_string()),
                query: "graph".to_string(),
                limit: None,
            },
            WorkflowStep::HttpFetch {
                id: Some("post".to_string()),
                url: "https://example.com".to_string(),
                method: "POST".to_string(),
                body: Some(json!({ "value": 1 })),
            },
            WorkflowStep::WriteMemory {
                id: Some("write".to_string()),
                content: "remember this".to_string(),
                memory_kind: "fact".to_string(),
            },
            WorkflowStep::Tool {
                id: Some("unknown-tool".to_string()),
                tool: "shell".to_string(),
                input: json!({ "command": "true" }),
            },
            WorkflowStep::Agent {
                id: Some("agent".to_string()),
                prompt: "Do work".to_string(),
            },
        ]);

        let graph = compile_workflow_definition(&definition).unwrap();

        for node in &graph.nodes {
            assert_eq!(node.timeout_ms, Some(7_000));
            assert_eq!(node.required_permissions, definition.permissions);
        }
        assert_eq!(graph.nodes[0].effect_class, EffectClass::ReadOnly);
        assert_eq!(graph.nodes[0].retry_policy.max_attempts, 3);
        assert_eq!(graph.nodes[1].effect_class, EffectClass::ReadOnly);
        assert_eq!(graph.nodes[1].retry_policy.max_attempts, 3);
        for node in &graph.nodes[2..] {
            assert_eq!(node.effect_class, EffectClass::NonIdempotentWrite);
            assert_eq!(node.retry_policy.max_attempts, 1);
        }
    }

    #[test]
    fn rejects_definitions_that_cannot_form_an_unambiguous_graph() {
        let empty_error = compile_workflow_definition(&workflow(Vec::new()))
            .unwrap_err()
            .to_string();
        assert!(empty_error.contains("has no steps"));

        let duplicate_error = compile_workflow_definition(&workflow(vec![
            WorkflowStep::Agent {
                id: Some("same".to_string()),
                prompt: "one".to_string(),
            },
            WorkflowStep::Agent {
                id: Some("same".to_string()),
                prompt: "two".to_string(),
            },
        ]))
        .unwrap_err()
        .to_string();
        assert!(duplicate_error.contains("duplicate step id 'same'"));
    }

    #[test]
    fn rejects_timeout_conversion_overflow() {
        let mut definition = workflow(vec![WorkflowStep::MemorySearch {
            id: None,
            query: "graph".to_string(),
            limit: None,
        }]);
        definition.timeout = Some(u64::MAX);

        let error = compile_workflow_definition(&definition)
            .unwrap_err()
            .to_string();
        assert!(error.contains("overflows graph milliseconds"));
    }

    #[test]
    fn rejects_workflows_above_the_hard_graph_node_ceiling() {
        let step_count = MAX_GRAPH_NODES + 1;
        let steps = (0..step_count)
            .map(|index| WorkflowStep::MemorySearch {
                id: Some(format!("search-{index}")),
                query: "graph".to_string(),
                limit: None,
            })
            .collect();

        let error = compile_workflow_definition(&workflow(steps))
            .unwrap_err()
            .to_string();

        assert!(error.contains(&format!("{step_count} steps")));
        assert!(error.contains(&format!("ceiling of {MAX_GRAPH_NODES}")));
    }

    #[test]
    fn accepts_workflows_at_the_hard_graph_node_ceiling() {
        let steps = (0..MAX_GRAPH_NODES)
            .map(|index| WorkflowStep::MemorySearch {
                id: Some(format!("search-{index}")),
                query: "graph".to_string(),
                limit: None,
            })
            .collect();

        let graph = compile_workflow_definition(&workflow(steps)).unwrap();

        assert_eq!(graph.nodes.len(), MAX_GRAPH_NODES);
        assert_eq!(graph.limits.max_nodes, MAX_GRAPH_NODES);
    }
}
