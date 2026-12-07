//! Frontier transitions for normal, expanded and revised execution graphs.
use super::{
    binding::{evaluate_predicate, record_node_output, BindingContext},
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

pub fn expansion_queues_mut(state: &mut Value) -> &mut Map<String, Value> {
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let graph = ensure_object(graph);
    let queues = graph
        .entry("expansionQueues".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(queues)
}

pub fn peek_expansion_work(
    state: &Value,
    node_id: &str,
) -> anyhow::Result<Option<ExpansionExecution>> {
    state
        .get("_graph")
        .and_then(|graph| graph.get("expansionQueues"))
        .and_then(|queues| queues.get(node_id))
        .and_then(Value::as_array)
        .and_then(|queue| queue.first())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(Into::into)
}

pub fn pop_expansion_work(
    state: &mut Value,
    node_id: &str,
) -> anyhow::Result<Option<ExpansionExecution>> {
    let queues = expansion_queues_mut(state);
    let Some(queue) = queues.get_mut(node_id).and_then(Value::as_array_mut) else {
        return Ok(None);
    };
    if queue.is_empty() {
        queues.remove(node_id);
        return Ok(None);
    }
    let value = queue.remove(0);
    if queue.is_empty() {
        queues.remove(node_id);
    }
    Ok(Some(serde_json::from_value(value)?))
}

pub fn push_front_expansion_work(
    state: &mut Value,
    node_id: &str,
    work: ExpansionExecution,
) -> anyhow::Result<()> {
    let queues = expansion_queues_mut(state);
    let queue = queues
        .entry(node_id.to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let queue = queue
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("expansion queue for '{node_id}' is corrupt"))?;
    queue.insert(0, serde_json::to_value(work)?);
    Ok(())
}

pub fn has_expansion_work(state: &Value, node_id: &str) -> bool {
    state
        .get("_graph")
        .and_then(|graph| graph.get("expansionQueues"))
        .and_then(|queues| queues.get(node_id))
        .and_then(Value::as_array)
        .is_some_and(|queue| !queue.is_empty())
}

pub fn clear_expansion_work(state: &mut Value, node_id: &str) {
    expansion_queues_mut(state).remove(node_id);
}

pub fn same_expansion(
    left: Option<&ExpansionExecution>,
    right: Option<&ExpansionExecution>,
) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.source_node_id == right.source_node_id
                && left.item_name == right.item_name
                && left.index == right.index
        }
        _ => false,
    }
}

pub fn enqueue_expansion_targets(
    graph: &GraphDefinition,
    source: &super::model::GraphNode,
    output: &Value,
    inputs: &Value,
    decisions: &mut Map<String, Value>,
    state: &mut Value,
) -> anyhow::Result<Vec<String>> {
    let NodeKind::Expand { item_name, .. } = &source.kind else {
        return Ok(Vec::new());
    };
    let items = output
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("expand output is missing its items array"))?;
    let mut vacuous = Vec::new();
    for edge in graph
        .edges
        .iter()
        .filter(|edge| edge.from_node_id == source.node_id)
    {
        if decisions.get(&edge.edge_id).and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let target = graph_node(graph, &edge.to_node_id)?;
        let consumes_item = target.input_bindings.iter().any(|binding| {
            matches!(
                &binding.value,
                super::model::ValueBinding::ExpansionItem {
                    item_name: binding_name,
                    ..
                } if binding_name == item_name
            )
        });
        if !consumes_item {
            continue;
        }
        if items.is_empty() {
            record_node_output(state, target, &Value::Array(Vec::new()))?;
            mark_vacuously_completed(state, &target.node_id);
            vacuous.push(target.node_id.clone());
            record_edge_decisions(
                graph,
                &target.node_id,
                inputs,
                state,
                EdgeOutcome::Success { approval: None },
            )?;
            continue;
        }
        let queue = expansion_queues_mut(state)
            .entry(target.node_id.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let queue = queue.as_array_mut().ok_or_else(|| {
            anyhow::anyhow!("expansion queue for target '{}' is corrupt", target.node_id)
        })?;
        for (index, item) in items.iter().enumerate() {
            queue.push(serde_json::to_value(ExpansionExecution {
                source_node_id: source.node_id.clone(),
                item_name: item_name.clone(),
                index,
                total: items.len(),
                item: item.clone(),
                attempt: 1,
            })?);
        }
    }
    Ok(vacuous)
}

pub fn record_edge_decisions(
    graph: &GraphDefinition,
    source_node_id: &str,
    inputs: &Value,
    state: &mut Value,
    outcome: EdgeOutcome<'_>,
) -> anyhow::Result<Map<String, Value>> {
    let context = BindingContext {
        inputs,
        state,
        expansion_item: None,
    };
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
        let decisions = incoming
            .iter()
            .map(|edge| edge_decision(state, &edge.edge_id))
            .collect::<Vec<_>>();
        let should_schedule = match node.kind {
            NodeKind::Join {
                mode: JoinMode::All,
            } => decisions.iter().all(Option::is_some) && decisions.contains(&Some(true)),
            NodeKind::Join {
                mode: JoinMode::Any,
            }
            | NodeKind::Tool { .. }
            | NodeKind::RestrictedAgent { .. }
            | NodeKind::Guard { .. }
            | NodeKind::Approval { .. }
            | NodeKind::Expand { .. }
            | NodeKind::Subgraph { .. }
            | NodeKind::OpaqueLegacy { .. } => decisions.contains(&Some(true)),
        };
        if should_schedule {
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
                        | NodeExecutionStatus::Skipped
                        | NodeExecutionStatus::EffectUnknown
                )
        })
        .map(|execution| execution.value.node_id.clone())
        .collect::<HashSet<_>>();
    completed.extend(vacuously_completed_nodes(state));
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

fn vacuously_completed_nodes(state: &Value) -> HashSet<String> {
    state
        .get("_graph")
        .and_then(|value| value.get("vacuouslyCompletedNodes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn mark_vacuously_completed(state: &mut Value, node_id: &str) {
    let mut completed = vacuously_completed_nodes(state);
    completed.insert(node_id.to_string());
    let mut values = completed.into_iter().collect::<Vec<_>>();
    values.sort();
    let root = ensure_object(state);
    let graph = root
        .entry("_graph".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    ensure_object(graph).insert("vacuouslyCompletedNodes".to_string(), json!(values));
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
