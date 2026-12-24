use std::collections::{HashMap, HashSet, VecDeque};

use super::model::{
    EdgeWhen, EffectClass, GraphDefinition, GraphNode, NodeKind, Predicate, ValueBinding,
    GRAPH_SCHEMA_VERSION,
};

pub const MAX_NODE_ATTEMPTS: u32 = 8;
pub const MAX_RETRY_BACKOFF_MS: u64 = 5 * 60 * 1_000;
pub const MAX_NODE_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MAX_NODE_INPUT_BINDINGS: usize = 64;
pub const MAX_GRAPH_DEFINITION_BYTES: usize = 1024 * 1024;
pub const MAX_GRAPH_FANOUT: usize = 16;
pub const MAX_GRAPH_REPLANS: u32 = 2;
/// The most an agent node's task may hold, in bytes.
pub const MAX_AGENT_PROMPT_BYTES: usize = 32 * 1024;

pub use miumiu_contracts::graph::{GraphValidationError, GraphValidationErrors, MAX_GRAPH_NODES};
use miumiu_contracts::{harness::is_profile_id, permission::InteractionMode};

struct Validator(Vec<GraphValidationError>);

impl Validator {
    fn err(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.0.push(GraphValidationError {
            path: path.into(),
            message: message.into(),
        });
    }

    fn nonempty(&mut self, path: impl Into<String>, value: &str, label: &str) {
        if value.trim().is_empty() {
            self.err(path, format!("{label} must not be empty"));
        }
    }

    fn pointer(&mut self, path: impl Into<String>, pointer: &str) {
        if !is_valid_json_pointer(pointer) {
            self.err(path, format!("'{pointer}' is not valid RFC 6901 JSON Pointer syntax"));
        }
    }

    fn finish(self) -> Result<(), GraphValidationErrors> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(GraphValidationErrors { errors: self.0 })
        }
    }
}

pub fn validate_graph(def: &GraphDefinition) -> Result<(), GraphValidationErrors> {
    let mut v = Validator(Vec::new());
    if def.schema_version != GRAPH_SCHEMA_VERSION {
        v.err("schemaVersion", format!("schema version {} is unsupported", def.schema_version));
    }
    v.nonempty("graphId", &def.graph_id, "graph id");
    if def.limits.max_nodes == 0 || def.limits.max_nodes > MAX_GRAPH_NODES {
        v.err("limits.maxNodes", format!("maxNodes must be 1..={MAX_GRAPH_NODES}"));
    }
    if def.limits.max_fanout == 0 || def.limits.max_fanout > MAX_GRAPH_FANOUT {
        v.err("limits.maxFanout", format!("maxFanout must be 1..={MAX_GRAPH_FANOUT}"));
    }
    if def.limits.max_replans > MAX_GRAPH_REPLANS {
        v.err("limits.maxReplans", format!("maxReplans cannot exceed {MAX_GRAPH_REPLANS}"));
    }
    if serde_json::to_vec(def).is_ok_and(|b| b.len() > MAX_GRAPH_DEFINITION_BYTES) {
        v.err("graph", format!("graph exceeds {MAX_GRAPH_DEFINITION_BYTES} bytes"));
    }
    if def.nodes.is_empty() {
        v.err("nodes", "graph must contain at least one node");
    } else if def.nodes.len() > def.limits.max_nodes {
        v.err("nodes", format!("node count exceeds maxNodes {}", def.limits.max_nodes));
    }

    let mut nodes = HashMap::<&str, &GraphNode>::new();
    for (i, node) in def.nodes.iter().enumerate() {
        let p = format!("nodes[{i}].nodeId");
        if node.node_id.trim().is_empty() {
            v.err(p, "node id must not be empty");
        } else if nodes.insert(node.node_id.as_str(), node).is_some() {
            v.err(p, format!("duplicate node id '{}'", node.node_id));
        }
    }

    v.nonempty("entryNodeId", &def.entry_node_id, "entry node id");
    if !def.entry_node_id.trim().is_empty() && !nodes.contains_key(def.entry_node_id.as_str()) {
        v.err("entryNodeId", format!("entry node '{}' does not exist", def.entry_node_id));
    }
    if def.terminal_node_ids.is_empty() {
        v.err("terminalNodeIds", "graph must declare at least one terminal node");
    }
    let mut terminals = HashSet::<&str>::new();
    for (i, t) in def.terminal_node_ids.iter().enumerate() {
        let p = format!("terminalNodeIds[{i}]");
        if t.trim().is_empty() {
            v.err(p, "terminal node id must not be empty");
        } else if !terminals.insert(t.as_str()) {
            v.err(p, format!("duplicate terminal node id '{t}'"));
        } else if !nodes.contains_key(t.as_str()) {
            v.err(p, format!("terminal node '{t}' does not exist"));
        }
    }

    let mut adj: HashMap<&str, Vec<&str>> = nodes.keys().map(|&id| (id, Vec::new())).collect();
    let mut rev = adj.clone();
    let mut indegree: HashMap<&str, usize> = nodes.keys().map(|&id| (id, 0)).collect();
    let mut outgoing: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut edge_ids = HashSet::<&str>::new();

    for (i, edge) in def.edges.iter().enumerate() {
        let base = format!("edges[{i}]");
        v.nonempty(format!("{base}.edgeId"), &edge.edge_id, "edge id");
        if !edge.edge_id.trim().is_empty() && !edge_ids.insert(edge.edge_id.as_str()) {
            v.err(format!("{base}.edgeId"), format!("duplicate edge id '{}'", edge.edge_id));
        }
        let from_ok = nodes.contains_key(edge.from_node_id.as_str());
        let to_ok = nodes.contains_key(edge.to_node_id.as_str());
        if !from_ok {
            v.err(format!("{base}.fromNodeId"), format!("source node '{}' does not exist", edge.from_node_id));
        }
        if !to_ok {
            v.err(format!("{base}.toNodeId"), format!("target node '{}' does not exist", edge.to_node_id));
        }
        if from_ok && to_ok {
            adj.get_mut(edge.from_node_id.as_str()).unwrap().push(edge.to_node_id.as_str());
            rev.get_mut(edge.to_node_id.as_str()).unwrap().push(edge.from_node_id.as_str());
            *indegree.get_mut(edge.to_node_id.as_str()).unwrap() += 1;
            outgoing.entry(edge.from_node_id.as_str()).or_default().push(i);
        }
    }

    let ctx = GraphCtx { def, nodes: &nodes, adj: &adj };
    for (i, edge) in def.edges.iter().enumerate() {
        let base = format!("edges[{i}].when");
        match &edge.when {
            EdgeWhen::Always => {}
            EdgeWhen::Predicate { predicate } => {
                ctx.check_predicate(&mut v, predicate, &base, &edge.from_node_id, true);
            }
            EdgeWhen::OnFailure { error_codes } => {
                for (ci, code) in error_codes.iter().enumerate() {
                    v.nonempty(format!("{base}.errorCodes[{ci}]"), code, "error code");
                }
            }
            EdgeWhen::OnApproval { .. }
                if !matches!(
                    nodes.get(edge.from_node_id.as_str()).map(|n| &n.kind),
                    Some(NodeKind::Approval { .. })
                ) =>
            {
                v.err(base, "onApproval edges must originate from an Approval node");
            }
            EdgeWhen::OnApproval { .. } => {}
        }
    }

    for (&src, targets) in &adj {
        if targets.len() > def.limits.max_fanout {
            v.err(format!("nodes[{src}].fanout"), format!("node '{src}' exceeding maxFanout {}", def.limits.max_fanout));
        }
        let always = outgoing
            .get(src)
            .into_iter()
            .flatten()
            .filter(|&&i| matches!(def.edges[i].when, EdgeWhen::Always))
            .count();
        if always > 1 {
            v.err(format!("nodes[{src}].edges"), "at most one unconditional outgoing edge allowed");
        }
    }
    for &t in &terminals {
        if adj.get(t).is_some_and(|targets| !targets.is_empty()) {
            v.err(format!("terminalNodeIds[{t}]"), format!("terminal node '{t}' must not have outgoing edges"));
        }
    }
    for (i, node) in def.nodes.iter().enumerate() {
        ctx.check_node(&mut v, node, i, &terminals, outgoing.get(node.node_id.as_str()).map(Vec::as_slice));
    }

    if nodes.contains_key(def.entry_node_id.as_str()) {
        let reachable = reachable_from([def.entry_node_id.as_str()], &adj);
        for &id in nodes.keys() {
            if !reachable.contains(id) {
                v.err(format!("nodes[{id}]"), format!("node '{id}' is not reachable from the entry node"));
            }
        }
    }
    let can_reach_terminal = reachable_from(terminals.iter().copied(), &rev);
    for &id in nodes.keys() {
        if !can_reach_terminal.contains(id) {
            v.err(format!("nodes[{id}]"), format!("node '{id}' cannot reach a terminal node"));
        }
    }
    if contains_cycle(&adj, &indegree) {
        v.err("edges", "graph must be acyclic; use retryPolicy instead of retry edges");
    }
    v.finish()
}

pub fn is_valid_json_pointer(pointer: &str) -> bool {
    if pointer.is_empty() {
        return true;
    }
    if !pointer.starts_with('/') {
        return false;
    }
    let mut chars = pointer.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

struct GraphCtx<'a> {
    def: &'a GraphDefinition,
    nodes: &'a HashMap<&'a str, &'a GraphNode>,
    adj: &'a HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> GraphCtx<'a> {
    fn check_node(
        &self,
        v: &mut Validator,
        node: &GraphNode,
        index: usize,
        terminals: &HashSet<&str>,
        outgoing: Option<&[usize]>,
    ) {
        let base = format!("nodes[{index}]");
        check_retry(v, node, &base);
        if node.input_bindings.len() > MAX_NODE_INPUT_BINDINGS {
            v.err(format!("{base}.inputBindings"), format!("exceeds {MAX_NODE_INPUT_BINDINGS} inputBindings"));
        }

        let mut targets = HashSet::new();
        for (bi, binding) in node.input_bindings.iter().enumerate() {
            let bbase = format!("{base}.inputBindings[{bi}]");
            v.pointer(format!("{bbase}.targetPointer"), &binding.target_pointer);
            if !targets.insert(binding.target_pointer.as_str()) {
                v.err(format!("{bbase}.targetPointer"), format!("duplicate input target '{}'", binding.target_pointer));
            } else if let Some(&overlap) = targets.iter().find(|&&other| {
                other != binding.target_pointer && pointers_overlap(other, &binding.target_pointer)
            }) {
                v.err(format!("{bbase}.targetPointer"), format!("input target '{}' overlaps target '{overlap}'", binding.target_pointer));
            }
            self.check_binding(v, &binding.value, &format!("{bbase}.value"), &node.node_id, false);
        }

        if let Some(pointer) = node.output_pointer.as_deref() {
            v.pointer(format!("{base}.outputPointer"), pointer);
            if is_reserved_state_pointer(pointer) {
                v.err(format!("{base}.outputPointer"), "outputPointer must not write under reserved scheduler paths");
            }
        }
        if let Some(binding) = node.idempotency_key.as_ref() {
            self.check_binding(v, binding, &format!("{base}.idempotencyKey"), &node.node_id, false);
            if matches!(binding, ValueBinding::State { .. }) {
                v.err(format!("{base}.idempotencyKey"), "idempotency keys cannot read mutable graph state");
            }
        }

        match &node.kind {
            NodeKind::Tool { tool_name, tool_schema_hash } => {
                v.nonempty(format!("{base}.toolName"), tool_name, "tool name");
                if tool_schema_hash.as_deref().is_some_and(|h| h.trim().is_empty()) {
                    v.err(format!("{base}.toolSchemaHash"), "tool schema hash must not be empty");
                }
            }
            NodeKind::RestrictedAgent { prompt, allowed_tools, .. } => {
                v.nonempty(format!("{base}.prompt"), prompt, "agent prompt");
                if !allowed_tools.is_empty() {
                    v.err(format!("{base}.allowedTools"), "RestrictedAgent allowedTools must be empty");
                }
                if node.effect_class.is_write() {
                    v.err(format!("{base}.effectClass"), "RestrictedAgent nodes cannot hide write effects");
                }
            }
            NodeKind::Guard { predicate } => {
                check_pure_control(v, node, &base, "Guard");
                self.check_predicate(v, predicate, &format!("{base}.predicate"), &node.node_id, false);
                let out = outgoing.unwrap_or_default();
                if !terminals.contains(node.node_id.as_str())
                    && (out.len() < 2 || !out.iter().any(|&i| matches!(self.def.edges[i].when, EdgeWhen::Predicate { .. })))
                {
                    v.err(format!("{base}.edges"), "non-terminal Guard requires >= 2 outgoing edges including a predicate");
                }
            }
            NodeKind::Approval { prompt } => {
                v.nonempty(format!("{base}.prompt"), prompt, "approval prompt");
                check_pure_control(v, node, &base, "Approval");
            }
            NodeKind::Agent { prompt, selection } => {
                v.nonempty(format!("{base}.prompt"), prompt, "agent prompt");
                if prompt.len() > MAX_AGENT_PROMPT_BYTES {
                    v.err(format!("{base}.prompt"), format!("agent prompt exceeds {MAX_AGENT_PROMPT_BYTES} bytes"));
                }
                // An agent call changes what its mode lets it, and the graph
                // learns none of it: only one held to plan may say it reads.
                let declared = match node.effect_class {
                    EffectClass::NonIdempotentWrite => true,
                    EffectClass::ReadOnly => selection.interaction_mode == Some(InteractionMode::Plan),
                    _ => false,
                };
                if !declared {
                    v.err(format!("{base}.effectClass"), "Agent nodes must declare NonIdempotentWrite, or ReadOnly when they ask for plan");
                }
                // Whether the harness exists is the call's to find out when it runs.
                if selection.harness.as_deref().is_some_and(|id| !is_profile_id(id)) {
                    v.err(format!("{base}.selection.harness"), "harness must be 1 to 64 lowercase letters, digits or '-'");
                }
            }
        }
    }

    fn check_predicate(&self, v: &mut Validator, predicate: &Predicate, path: &str, consumer: &str, allow_self: bool) {
        match predicate {
            Predicate::Equals { left, right }
            | Predicate::NotEquals { left, right }
            | Predicate::GreaterThan { left, right }
            | Predicate::GreaterThanOrEqual { left, right }
            | Predicate::LessThan { left, right }
            | Predicate::LessThanOrEqual { left, right } => {
                self.check_binding(v, left, &format!("{path}.left"), consumer, allow_self);
                self.check_binding(v, right, &format!("{path}.right"), consumer, allow_self);
            }
            Predicate::Exists { value } | Predicate::Truthy { value } => {
                self.check_binding(v, value, &format!("{path}.value"), consumer, allow_self);
            }
            Predicate::And { predicates } | Predicate::Or { predicates } => {
                if predicates.is_empty() {
                    v.err(path, "logical predicates must contain at least one child");
                }
                for (i, child) in predicates.iter().enumerate() {
                    self.check_predicate(v, child, &format!("{path}.predicates[{i}]"), consumer, allow_self);
                }
            }
            Predicate::Not { predicate } => {
                self.check_predicate(v, predicate, &format!("{path}.predicate"), consumer, allow_self);
            }
        }
    }

    fn check_binding(&self, v: &mut Validator, binding: &ValueBinding, path: &str, consumer: &str, allow_self: bool) {
        match binding {
            ValueBinding::Literal { .. } => {}
            ValueBinding::Input { pointer } => v.pointer(format!("{path}.pointer"), pointer),
            ValueBinding::State { pointer } => {
                v.pointer(format!("{path}.pointer"), pointer);
                if is_reserved_state_pointer(pointer) {
                    v.err(format!("{path}.pointer"), "state bindings cannot read reserved '/nodes' or '/_graph' scheduler data");
                }
            }
            ValueBinding::NodeOutput { node_id, pointer } => {
                v.nonempty(format!("{path}.nodeId"), node_id, "source node id");
                if !node_id.trim().is_empty() && !self.nodes.contains_key(node_id.as_str()) {
                    v.err(format!("{path}.nodeId"), format!("source node '{node_id}' does not exist"));
                }
                v.pointer(format!("{path}.pointer"), pointer);
                let producer = node_id.as_str();
                if !self.nodes.contains_key(producer) || !self.nodes.contains_key(consumer) {
                    return;
                }
                if producer == consumer {
                    if !allow_self {
                        v.err(path, format!("node output '{producer}' is unavailable while '{consumer}' runs"));
                    }
                    return;
                }
                if !reachable_from([producer], self.adj).contains(consumer) {
                    v.err(path, format!("node output '{producer}' must come from an upstream node of '{consumer}'"));
                }
            }
        }
    }
}

fn check_retry(v: &mut Validator, node: &GraphNode, base: &str) {
    if node.retry_policy.max_attempts == 0 || node.retry_policy.max_attempts > MAX_NODE_ATTEMPTS {
        v.err(format!("{base}.retryPolicy.maxAttempts"), format!("maxAttempts must be 1..={MAX_NODE_ATTEMPTS}"));
    }
    if node.retry_policy.initial_backoff_ms > MAX_RETRY_BACKOFF_MS {
        v.err(format!("{base}.retryPolicy.initialBackoffMs"), format!("initialBackoffMs cannot exceed {MAX_RETRY_BACKOFF_MS}"));
    }
    if node.retry_policy.max_backoff_ms.is_some_and(|max| max > MAX_RETRY_BACKOFF_MS || max < node.retry_policy.initial_backoff_ms) {
        v.err(format!("{base}.retryPolicy.maxBackoffMs"), "invalid maxBackoffMs");
    }
    if node.timeout_ms.is_some_and(|t| t == 0 || t > MAX_NODE_TIMEOUT_MS) {
        v.err(format!("{base}.timeoutMs"), format!("timeoutMs must be 1..={MAX_NODE_TIMEOUT_MS}"));
    }
    match node.effect_class {
        EffectClass::IdempotentWrite if node.idempotency_key.is_none() => {
            v.err(format!("{base}.idempotencyKey"), "idempotent writes require a stable idempotencyKey");
        }
        EffectClass::NonIdempotentWrite => {
            if node.retry_policy.max_attempts != 1 {
                v.err(format!("{base}.retryPolicy.maxAttempts"), "non-idempotent writes must use maxAttempts=1");
            }
            if node.idempotency_key.is_some() {
                v.err(format!("{base}.idempotencyKey"), "idempotencyKey requires idempotentWrite");
            }
        }
        _ => {}
    }
}

fn check_pure_control(v: &mut Validator, node: &GraphNode, base: &str, kind: &str) {
    if node.effect_class != EffectClass::Pure {
        v.err(format!("{base}.effectClass"), format!("{kind} nodes must be pure"));
    }
    if node.retry_policy.max_attempts != 1 {
        v.err(format!("{base}.retryPolicy.maxAttempts"), format!("{kind} nodes do not use retry attempts"));
    }
}

fn is_reserved_state_pointer(pointer: &str) -> bool {
    pointer.is_empty()
        || pointer == "/nodes"
        || pointer.starts_with("/nodes/")
        || pointer == "/_graph"
        || pointer.starts_with("/_graph/")
}

fn pointers_overlap(left: &str, right: &str) -> bool {
    left.is_empty()
        || right.is_empty()
        || left == right
        || left.strip_prefix(right).is_some_and(|s| s.starts_with('/'))
        || right.strip_prefix(left).is_some_and(|s| s.starts_with('/'))
}

fn contains_cycle(adj: &HashMap<&str, Vec<&str>>, incoming: &HashMap<&str, usize>) -> bool {
    let mut indegree = incoming.clone();
    let mut queue: VecDeque<&str> = indegree.iter().filter_map(|(&n, &d)| (d == 0).then_some(n)).collect();
    let mut visited = 0;
    while let Some(node) = queue.pop_front() {
        visited += 1;
        if let Some(targets) = adj.get(node) {
            for &target in targets {
                let degree = indegree.get_mut(target).expect("known target");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(target);
                }
            }
        }
    }
    visited != adj.len()
}

fn reachable_from<'a>(
    starts: impl IntoIterator<Item = &'a str>,
    adj: &HashMap<&'a str, Vec<&'a str>>,
) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    for start in starts {
        if seen.insert(start) {
            queue.push_back(start);
        }
    }
    while let Some(node) = queue.pop_front() {
        if let Some(targets) = adj.get(node) {
            for &target in targets {
                if seen.insert(target) {
                    queue.push_back(target);
                }
            }
        }
    }
    seen
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::model::{GraphEdge, GraphLimits, NodeInputBinding, RetryPolicy};
    use super::*;

    fn tool_node(id: &str) -> GraphNode {
        GraphNode {
            node_id: id.to_string(),
            kind: NodeKind::Tool { tool_name: "read".into(), tool_schema_hash: None },
            effect_class: EffectClass::ReadOnly,
            input_bindings: Vec::new(),
            output_pointer: Some(format!("/{id}")),
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
        }
    }

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge { edge_id: id.into(), from_node_id: from.into(), to_node_id: to.into(), when: EdgeWhen::Always }
    }

    fn linear() -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "linear".into(),
            entry_node_id: "start".into(),
            terminal_node_ids: vec!["finish".into()],
            nodes: vec![tool_node("start"), tool_node("finish")],
            edges: vec![edge("start-finish", "start", "finish")],
            limits: GraphLimits::default(),
        }
    }

    fn has_err(errors: &GraphValidationErrors, needle: &str) -> bool {
        errors.errors.iter().any(|e| e.path.contains(needle) || e.message.contains(needle))
    }

    #[test]
    fn validates_topology_cycles_limits_pointers_and_safety() {
        validate_graph(&linear()).unwrap();

        let mut bad = linear();
        bad.nodes.extend([tool_node("start"), tool_node("orphan")]);
        bad.edges.extend([edge("dangling", "missing", "finish"), edge("finish-start", "finish", "start")]);
        bad.limits.max_nodes = MAX_GRAPH_NODES + 1;
        bad.limits.max_fanout = MAX_GRAPH_FANOUT + 1;
        bad.limits.max_replans = MAX_GRAPH_REPLANS + 1;
        let errors = validate_graph(&bad).unwrap_err();
        for needle in ["duplicate node id", "does not exist", "not reachable from the entry", "must not have outgoing edges", "must be acyclic", "limits.maxNodes", "limits.maxFanout", "limits.maxReplans"] {
            assert!(has_err(&errors, needle), "missing '{needle}' in {errors}");
        }

        let mut fanout = linear();
        fanout.limits.max_fanout = 1;
        fanout.nodes.push(tool_node("extra"));
        fanout.edges.extend([edge("start-extra", "start", "extra"), edge("extra-finish", "extra", "finish")]);
        assert!(has_err(&validate_graph(&fanout).unwrap_err(), "exceeding maxFanout"));

        assert!(is_valid_json_pointer("") && is_valid_json_pointer("/a~0b/~1"));
        assert!(!is_valid_json_pointer("a") && !is_valid_json_pointer("/a~2"));

        let mut g = linear();
        g.nodes[0].input_bindings = vec![
            NodeInputBinding { target_pointer: "/items".into(), value: ValueBinding::Literal { value: json!([]) } },
            NodeInputBinding { target_pointer: "/items/0".into(), value: ValueBinding::State { pointer: "/nodes/finish".into() } },
        ];
        g.nodes[0].output_pointer = Some("/_graph/edgeDecisions/fake".into());
        let errors = validate_graph(&g).unwrap_err();
        assert!(has_err(&errors, "overlaps target") && has_err(&errors, "scheduler data") && has_err(&errors, "reserved scheduler paths"));

        let mut ok = linear();
        ok.nodes[1].input_bindings.push(NodeInputBinding {
            target_pointer: "/value".into(),
            value: ValueBinding::NodeOutput { node_id: "start".into(), pointer: String::new() },
        });
        validate_graph(&ok).unwrap();

        let mut safety = linear();
        safety.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        safety.nodes[0].retry_policy.max_attempts = 2;
        safety.nodes[1].effect_class = EffectClass::IdempotentWrite;
        let errors = validate_graph(&safety).unwrap_err();
        assert!(has_err(&errors, "idempotencyKey") && has_err(&errors, "maxAttempts"));

        let mut restricted = linear();
        restricted.nodes[0].kind = NodeKind::RestrictedAgent { prompt: "Plan".into(), allowed_tools: vec!["read".into()], output_schema: Some(json!({"type": "object"})) };
        assert!(has_err(&validate_graph(&restricted).unwrap_err(), "allowedTools"));
    }

    /// An agent node's task is not empty and holds at most 32 KiB. It
    /// declares that it may write, unless it asks for plan, when it may
    /// declare that it only reads. The harness it names takes a harness
    /// id's form; whether one exists is for its call to find out.
    #[test]
    fn validates_agent_nodes_by_task_mode_and_harness() {
        use miumiu_contracts::permission::{CallSelection, InteractionMode, RuntimeMode};
        let agent = |prompt: String, selection: CallSelection, effect_class: EffectClass| {
            let mut graph = linear();
            graph.nodes[0].kind = NodeKind::Agent { prompt, selection };
            graph.nodes[0].effect_class = effect_class;
            validate_graph(&graph)
        };
        let task = || "work".to_string();
        let plan = CallSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() };
        let default = CallSelection { interaction_mode: Some(InteractionMode::Default), ..Default::default() };

        agent(task(), CallSelection::default(), EffectClass::NonIdempotentWrite).unwrap();
        agent("a".repeat(MAX_AGENT_PROMPT_BYTES), CallSelection::default(), EffectClass::NonIdempotentWrite).unwrap();
        let errors = agent("a".repeat(MAX_AGENT_PROMPT_BYTES + 1), CallSelection::default(), EffectClass::NonIdempotentWrite).unwrap_err();
        assert!(has_err(&errors, "nodes[0].prompt") && has_err(&errors, "exceeds 32768 bytes"), "{errors}");
        // A multibyte task counts its bytes: 10923 three-byte characters are 32769 bytes.
        assert!(has_err(&agent("界".repeat(10_923), CallSelection::default(), EffectClass::NonIdempotentWrite).unwrap_err(), "exceeds"));
        assert!(has_err(&agent(" ".into(), CallSelection::default(), EffectClass::NonIdempotentWrite).unwrap_err(), "agent prompt must not be empty"));

        agent(task(), plan.clone(), EffectClass::ReadOnly).unwrap();
        agent(task(), plan.clone(), EffectClass::NonIdempotentWrite).unwrap();
        let wider = CallSelection { runtime_mode: Some(RuntimeMode::FullAccess), ..plan.clone() };
        agent(task(), wider, EffectClass::ReadOnly).unwrap();
        for (selection, effect_class) in [
            (CallSelection::default(), EffectClass::ReadOnly),
            (default, EffectClass::ReadOnly),
            (plan.clone(), EffectClass::Pure),
            (CallSelection::default(), EffectClass::Pure),
        ] {
            let errors = agent(task(), selection.clone(), effect_class).unwrap_err();
            assert!(has_err(&errors, "nodes[0].effectClass"), "{selection:?} {effect_class:?}: {errors}");
        }

        for harness in ["builtin", "codex", "nowhere-yet"] {
            let selection = CallSelection { harness: Some(harness.into()), ..Default::default() };
            agent(task(), selection, EffectClass::NonIdempotentWrite).unwrap();
        }
        for harness in ["", "Codex", "my_agent", &"a".repeat(65)] {
            let selection = CallSelection { harness: Some(harness.into()), ..Default::default() };
            let errors = agent(task(), selection, EffectClass::NonIdempotentWrite).unwrap_err();
            assert!(has_err(&errors, "nodes[0].selection.harness"), "{harness}: {errors}");
        }
    }
}
