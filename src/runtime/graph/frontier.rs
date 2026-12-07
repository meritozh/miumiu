//! Frontier transitions for execution graphs.
use super::{
    binding::{evaluate_predicate, BindingContext},
    journal::Stored,
    model::*,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
pub enum EdgeOutcome<'a> {
    Success { approval: Option<bool> },
    Failure(&'a str),
}

pub fn graph_node<'a>(
    graph: &'a GraphDefinition,
    node_id: &str,
) -> anyhow::Result<&'a super::model::GraphNode> {
    graph
        .nodes
        .iter()
        .find(|node| node.node_id == node_id)
        .ok_or_else(|| anyhow::anyhow!("graph node '{node_id}' is missing"))
}

pub fn record_edge_decisions(
    graph: &GraphDefinition,
    source_node_id: &str,
    inputs: &Value,
    state: &mut Value,
    outcome: EdgeOutcome<'_>,
) -> anyhow::Result<Map<String, Value>> {
    let context = BindingContext { inputs, state };
    let mut decisions = Map::new();
    for edge in graph
        .edges
        .iter()
        .filter(|edge| edge.from_node_id == source_node_id)
    {
        let active = match (&outcome, &edge.when) {
            (EdgeOutcome::Success { .. }, EdgeWhen::Always) => true,
            (EdgeOutcome::Success { .. }, EdgeWhen::Predicate { predicate }) => {
                evaluate_predicate(predicate, &context)?
            }
            (
                EdgeOutcome::Success {
                    approval: Some(actual),
                },
                EdgeWhen::OnApproval { approved },
            ) => actual == approved,
            (EdgeOutcome::Failure(actual), EdgeWhen::OnFailure { error_codes }) => {
                error_codes.is_empty() || error_codes.iter().any(|code| code == actual)
            }
            _ => false,
        };
        decisions.insert(edge.edge_id.clone(), Value::Bool(active));
    }
    let decision_store = edge_decisions_mut(state);
    for (edge_id, active) in &decisions {
        decision_store.insert(edge_id.clone(), active.clone());
    }
    Ok(decisions)
}

pub fn propagate_skips(
    graph: &GraphDefinition,
    state: &mut Value,
    completed: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let mut skipped = skipped_nodes(state);
    let before = skipped.clone();
    loop {
        let mut changed = false;
        for node in &graph.nodes {
            if node.node_id == graph.entry_node_id
                || completed.contains(&node.node_id)
                || skipped.contains(&node.node_id)
            {
                continue;
            }
            let incoming = graph
                .edges
                .iter()
                .filter(|edge| edge.to_node_id == node.node_id)
                .collect::<Vec<_>>();
            if incoming.is_empty() {
                continue;
            }
            let all_decided_inactive = incoming
                .iter()
                .all(|edge| edge_decision(state, &edge.edge_id).is_some_and(|active| !active));
            if !all_decided_inactive {
                continue;
            }
            skipped.insert(node.node_id.clone());
            for edge in graph
                .edges
                .iter()
                .filter(|edge| edge.from_node_id == node.node_id)
            {
                edge_decisions_mut(state).insert(edge.edge_id.clone(), Value::Bool(false));
            }
            changed = true;
        }
        if !changed {
            break;
        }
    }
    set_skipped_nodes(state, &skipped);
    let mut newly_skipped = skipped.difference(&before).cloned().collect::<Vec<_>>();
    newly_skipped.sort();
    Ok(newly_skipped)
}

pub fn compute_ready(
    graph: &GraphDefinition,
    state: &Value,
    completed: &HashSet<String>,
    current_ready: &[String],
) -> Vec<String> {
    let skipped = skipped_nodes(state);
    let mut ready = Vec::new();
    for node in &graph.nodes {
        if node.node_id == graph.entry_node_id
            || completed.contains(&node.node_id)
            || skipped.contains(&node.node_id)
            || current_ready.contains(&node.node_id)
        {
            continue;
        }
        let incoming = graph
            .edges
            .iter()
            .filter(|edge| edge.to_node_id == node.node_id)
            .collect::<Vec<_>>();
        if incoming.is_empty() {
            continue;
        }
        if incoming
            .iter()
            .any(|edge| edge_decision(state, &edge.edge_id) == Some(true))
        {
            ready.push(node.node_id.clone());
        }
    }
    ready
}

fn edge_decisions_mut(state: &mut Value) -> &mut Map<String, Value> {
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let graph = ensure_object(graph);
    let decisions = graph
        .entry("edgeDecisions".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(decisions)
}

fn edge_decision(state: &Value, edge_id: &str) -> Option<bool> {
    state
        .get("_graph")?
        .get("edgeDecisions")?
        .get(edge_id)?
        .as_bool()
}

fn skipped_nodes(state: &Value) -> HashSet<String> {
    state
        .get("_graph")
        .and_then(|value| value.get("skippedNodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn set_skipped_nodes(state: &mut Value, skipped: &HashSet<String>) {
    let mut values = skipped.iter().cloned().collect::<Vec<_>>();
    values.sort();
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(graph).insert("skippedNodes".to_string(), json!(values));
}

pub fn clear_graph_scheduler_state(state: &mut Value) {
    if let Some(object) = state.as_object_mut() {
        object.remove("_graph");
    }
}

pub fn ensure_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value
        .as_object_mut()
        .expect("value was initialized as an object")
}

pub fn completed_node_ids(
    executions: &[Stored<NodeExecution>],
    state: &Value,
    plan_revision: u32,
) -> HashSet<String> {
    let mut completed = executions
        .iter()
        .filter(|execution| {
            execution.value.plan_revision == plan_revision
                && matches!(
                    execution.value.status,
                    NodeExecutionStatus::Succeeded
                        | NodeExecutionStatus::Failed
                        | NodeExecutionStatus::EffectUnknown
                )
        })
        .map(|execution| execution.value.node_id.clone())
        .collect::<HashSet<_>>();
    completed.extend(
        state
            .pointer("/_graph/retainedNodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    completed
}

pub fn completed_terminal(graph: &GraphDefinition, completed: &HashSet<String>) -> bool {
    graph
        .terminal_node_ids
        .iter()
        .any(|node_id| completed.contains(node_id))
}

pub fn graph_output(graph: &GraphDefinition, state: &Value) -> Value {
    let nodes = state.get("nodes").and_then(Value::as_object);
    if graph.terminal_node_ids.len() == 1 {
        return nodes
            .and_then(|nodes| nodes.get(&graph.terminal_node_ids[0]))
            .cloned()
            .unwrap_or(Value::Null);
    }

    let mut output = Map::new();
    for terminal_node_id in &graph.terminal_node_ids {
        if let Some(value) = nodes.and_then(|nodes| nodes.get(terminal_node_id)) {
            output.insert(terminal_node_id.clone(), value.clone());
        }
    }
    Value::Object(output)
}
