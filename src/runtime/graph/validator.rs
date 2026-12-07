use std::collections::{HashMap, HashSet, VecDeque};

use super::model::{
    EdgeWhen, EffectClass, GraphDefinition, GraphNode, NodeKind, Predicate, TemplateCandidate,
    ValueBinding, WorkflowTemplateVersion, GRAPH_SCHEMA_VERSION,
};

pub const MAX_NODE_ATTEMPTS: u32 = 8;
pub const MAX_RETRY_BACKOFF_MS: u64 = 5 * 60 * 1_000;
pub const MAX_NODE_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;
pub const MAX_NODE_INPUT_BINDINGS: usize = 64;
pub const MAX_GRAPH_DEFINITION_BYTES: usize = 1024 * 1024;
pub const MAX_GRAPH_FANOUT: usize = 16;
pub const MAX_GRAPH_REPLANS: u32 = 2;
const MAX_JSON_POINTER_BYTES: usize = 4_096;
const MAX_JSON_POINTER_SEGMENTS: usize = 64;

pub use miumiu_contracts::graph::{GraphValidationError, GraphValidationErrors, MAX_GRAPH_NODES};

struct Validator {
    errors: Vec<GraphValidationError>,
}

impl Validator {
    fn new() -> Self {
        Self { errors: Vec::new() }
    }

    fn err(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.errors.push(GraphValidationError {
            path: path.into(),
            message: message.into(),
        });
    }

    fn nonempty(&mut self, path: impl Into<String>, value: &str, label: &str) {
        if value.trim().is_empty() {
            self.err(path, format!("{label} must not be empty"));
        }
    }

    fn schema_version(&mut self, actual: u32, label: &str) {
        if actual != GRAPH_SCHEMA_VERSION {
            self.err(
                "schemaVersion",
                format!(
                    "{label} schema version {actual} is unsupported; expected {GRAPH_SCHEMA_VERSION}"
                ),
            );
        }
    }

    fn pointer(&mut self, path: impl Into<String>, pointer: &str) {
        let path = path.into();
        if !is_valid_json_pointer(pointer) {
            self.err(
                path,
                format!("'{pointer}' is not valid RFC 6901 JSON Pointer syntax"),
            );
            return;
        }
        if pointer.len() > MAX_JSON_POINTER_BYTES {
            self.err(
                path.clone(),
                format!("JSON Pointer exceeds {MAX_JSON_POINTER_BYTES} bytes"),
            );
        }
        if !pointer.is_empty() && pointer[1..].split('/').count() > MAX_JSON_POINTER_SEGMENTS {
            self.err(
                path,
                format!("JSON Pointer exceeds {MAX_JSON_POINTER_SEGMENTS} segments"),
            );
        }
    }

    fn finish(self) -> Result<(), GraphValidationErrors> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(GraphValidationErrors {
                errors: self.errors,
            })
        }
    }
}

pub fn validate_graph(definition: &GraphDefinition) -> Result<(), GraphValidationErrors> {
    let mut v = Validator::new();
    v.schema_version(definition.schema_version, "graph definition");
    v.nonempty("graphId", &definition.graph_id, "graph id");

    if definition.limits.max_nodes == 0 || definition.limits.max_nodes > MAX_GRAPH_NODES {
        v.err(
            "limits.maxNodes",
            format!("maxNodes must be between 1 and {MAX_GRAPH_NODES}"),
        );
    }
    if definition.limits.max_fanout == 0 || definition.limits.max_fanout > MAX_GRAPH_FANOUT {
        v.err(
            "limits.maxFanout",
            format!("maxFanout must be between 1 and {MAX_GRAPH_FANOUT}"),
        );
    }
    if definition.limits.max_replans > MAX_GRAPH_REPLANS {
        v.err(
            "limits.maxReplans",
            format!("maxReplans cannot exceed {MAX_GRAPH_REPLANS}"),
        );
    }
    if serde_json::to_vec(definition)
        .is_ok_and(|encoded| encoded.len() > MAX_GRAPH_DEFINITION_BYTES)
    {
        v.err(
            "graph",
            format!("serialized graph exceeds the maximum of {MAX_GRAPH_DEFINITION_BYTES} bytes"),
        );
    }

    if definition.nodes.is_empty() {
        v.err("nodes", "graph must contain at least one node");
    } else if definition.nodes.len() > definition.limits.max_nodes {
        v.err(
            "nodes",
            format!(
                "graph has {} nodes, exceeding maxNodes {}",
                definition.nodes.len(),
                definition.limits.max_nodes
            ),
        );
    }

    let mut nodes = HashMap::<&str, &GraphNode>::new();
    for (index, node) in definition.nodes.iter().enumerate() {
        let path = format!("nodes[{index}].nodeId");
        if node.node_id.trim().is_empty() {
            v.err(path, "node id must not be empty");
        } else if nodes.insert(node.node_id.as_str(), node).is_some() {
            v.err(path, format!("duplicate node id '{}'", node.node_id));
        }
    }

    v.nonempty("entryNodeId", &definition.entry_node_id, "entry node id");
    if !definition.entry_node_id.trim().is_empty()
        && !nodes.contains_key(definition.entry_node_id.as_str())
    {
        v.err(
            "entryNodeId",
            format!("entry node '{}' does not exist", definition.entry_node_id),
        );
    }

    if definition.terminal_node_ids.is_empty() {
        v.err(
            "terminalNodeIds",
            "graph must declare at least one terminal node",
        );
    }
    let mut terminal_ids = HashSet::<&str>::new();
    for (index, terminal) in definition.terminal_node_ids.iter().enumerate() {
        let path = format!("terminalNodeIds[{index}]");
        if terminal.trim().is_empty() {
            v.err(path, "terminal node id must not be empty");
        } else if !terminal_ids.insert(terminal.as_str()) {
            v.err(path, format!("duplicate terminal node id '{terminal}'"));
        } else if !nodes.contains_key(terminal.as_str()) {
            v.err(path, format!("terminal node '{terminal}' does not exist"));
        }
    }

    let mut adj: HashMap<&str, Vec<&str>> =
        nodes.keys().map(|&id| (id, Vec::new())).collect();
    let mut rev = adj.clone();
    let mut indegree: HashMap<&str, usize> = nodes.keys().map(|&id| (id, 0)).collect();
    let mut outgoing: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut edge_ids = HashSet::<&str>::new();

    for (index, edge) in definition.edges.iter().enumerate() {
        let base = format!("edges[{index}]");
        v.nonempty(format!("{base}.edgeId"), &edge.edge_id, "edge id");
        if !edge.edge_id.trim().is_empty() && !edge_ids.insert(edge.edge_id.as_str()) {
            v.err(
                format!("{base}.edgeId"),
                format!("duplicate edge id '{}'", edge.edge_id),
            );
        }
        let from_ok = nodes.contains_key(edge.from_node_id.as_str());
        let to_ok = nodes.contains_key(edge.to_node_id.as_str());
        if !from_ok {
            v.err(
                format!("{base}.fromNodeId"),
                format!("source node '{}' does not exist", edge.from_node_id),
            );
        }
        if !to_ok {
            v.err(
                format!("{base}.toNodeId"),
                format!("target node '{}' does not exist", edge.to_node_id),
            );
        }
        if from_ok && to_ok {
            adj.get_mut(edge.from_node_id.as_str())
                .unwrap()
                .push(edge.to_node_id.as_str());
            rev.get_mut(edge.to_node_id.as_str())
                .unwrap()
                .push(edge.from_node_id.as_str());
            *indegree.get_mut(edge.to_node_id.as_str()).unwrap() += 1;
            outgoing
                .entry(edge.from_node_id.as_str())
                .or_default()
                .push(index);
        }
    }

    let ctx = GraphCtx {
        def: definition,
        nodes: &nodes,
        adj: &adj,
    };

    for (index, edge) in definition.edges.iter().enumerate() {
        let base = format!("edges[{index}].when");
        match &edge.when {
            EdgeWhen::Always => {}
            EdgeWhen::Predicate { predicate } => {
                ctx.check_predicate(&mut v, predicate, &base, &edge.from_node_id, true);
            }
            EdgeWhen::OnFailure { error_codes } => {
                let mut codes = HashSet::new();
                for (code_idx, code) in error_codes.iter().enumerate() {
                    let path = format!("{base}.errorCodes[{code_idx}]");
                    if code.trim().is_empty() {
                        v.err(path, "error code must not be empty");
                    } else if !codes.insert(code.as_str()) {
                        v.err(path, format!("duplicate error code '{code}'"));
                    }
                }
            }
            EdgeWhen::OnApproval { .. } => {
                if !matches!(
                    nodes
                        .get(edge.from_node_id.as_str())
                        .map(|node| &node.kind),
                    Some(NodeKind::Approval { .. })
                ) {
                    v.err(
                        base,
                        "onApproval edges must originate from an Approval node",
                    );
                }
            }
        }
    }

    for (&source, targets) in &adj {
        if targets.len() > definition.limits.max_fanout {
            v.err(
                format!("nodes[{source}].fanout"),
                format!(
                    "node '{source}' has fanout {}, exceeding maxFanout {}",
                    targets.len(),
                    definition.limits.max_fanout
                ),
            );
        }
        let always_count = outgoing
            .get(source)
            .into_iter()
            .flatten()
            .filter(|&&i| matches!(definition.edges[i].when, EdgeWhen::Always))
            .count();
        if always_count > 1 {
            v.err(
                format!("nodes[{source}].edges"),
                "a node may have at most one unconditional outgoing edge",
            );
        }
    }

    for &terminal in &terminal_ids {
        if adj.get(terminal).is_some_and(|targets| !targets.is_empty()) {
            v.err(
                format!("terminalNodeIds[{terminal}]"),
                format!("terminal node '{terminal}' must not have outgoing edges"),
            );
        }
    }

    for (index, node) in definition.nodes.iter().enumerate() {
        ctx.check_node(
            &mut v,
            node,
            index,
            &terminal_ids,
            outgoing.get(node.node_id.as_str()).map(Vec::as_slice),
        );
    }

    if nodes.contains_key(definition.entry_node_id.as_str()) {
        let reachable = reachable_from([definition.entry_node_id.as_str()], &adj);
        for &node_id in nodes.keys() {
            if !reachable.contains(node_id) {
                v.err(
                    format!("nodes[{node_id}]"),
                    format!("node '{node_id}' is not reachable from the entry node"),
                );
            }
        }
    }

    let can_reach_terminal = reachable_from(terminal_ids.iter().copied(), &rev);
    for &node_id in nodes.keys() {
        if !can_reach_terminal.contains(node_id) {
            v.err(
                format!("nodes[{node_id}]"),
                format!("node '{node_id}' cannot reach a terminal node"),
            );
        }
    }

    if contains_cycle(&adj, &indegree) {
        v.err(
            "edges",
            "graph must be acyclic; use retryPolicy instead of retry edges",
        );
    }

    v.finish()
}

pub fn validate_template_candidate(
    candidate: &TemplateCandidate,
) -> Result<(), GraphValidationErrors> {
    let mut v = Validator {
        errors: validate_graph(&candidate.proposed_graph)
            .err()
            .map_or_else(Vec::new, |e| e.errors),
    };
    v.schema_version(candidate.schema_version, "template candidate");
    v.nonempty("candidateId", &candidate.candidate_id, "candidate id");
    v.nonempty("intent", &candidate.intent, "intent");
    if candidate.revision == 0 {
        v.err("revision", "candidate revision must be at least 1");
    }
    if candidate.origin_run_ids.is_empty() {
        v.err(
            "originRunIds",
            "candidate must cite at least one originating run",
        );
    }
    v.finish()
}

pub fn validate_template_version(
    template: &WorkflowTemplateVersion,
) -> Result<(), GraphValidationErrors> {
    let mut v = Validator {
        errors: validate_graph(&template.graph)
            .err()
            .map_or_else(Vec::new, |e| e.errors),
    };
    v.schema_version(template.schema_version, "workflow template version");
    v.nonempty("templateId", &template.template_id, "template id");
    v.nonempty("name", &template.name, "template name");
    v.nonempty("intent", &template.intent, "intent");
    v.nonempty(
        "originCandidateId",
        &template.origin_candidate_id,
        "origin candidate id",
    );
    v.nonempty("contentHash", &template.content_hash, "content hash");
    if template.version == 0 {
        v.err("version", "template version must be at least 1");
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
            v.err(
                format!("{base}.inputBindings"),
                format!(
                    "node has {} input bindings, exceeding the maximum of {MAX_NODE_INPUT_BINDINGS}",
                    node.input_bindings.len()
                ),
            );
        }

        let mut targets = HashSet::new();
        for (bi, binding) in node.input_bindings.iter().enumerate() {
            let bbase = format!("{base}.inputBindings[{bi}]");
            v.pointer(format!("{bbase}.targetPointer"), &binding.target_pointer);
            if !targets.insert(binding.target_pointer.as_str()) {
                v.err(
                    format!("{bbase}.targetPointer"),
                    format!("duplicate input target '{}'", binding.target_pointer),
                );
            } else if let Some(&overlap) = targets.iter().find(|&&other| {
                other != binding.target_pointer && pointers_overlap(other, &binding.target_pointer)
            }) {
                v.err(
                    format!("{bbase}.targetPointer"),
                    format!(
                        "input target '{}' overlaps target '{overlap}'; bindings must write disjoint locations",
                        binding.target_pointer
                    ),
                );
            }
            self.check_binding(
                v,
                &binding.value,
                &format!("{bbase}.value"),
                &node.node_id,
                false,
            );
        }

        if let Some(pointer) = node.output_pointer.as_deref() {
            v.pointer(format!("{base}.outputPointer"), pointer);
            if is_reserved_state_pointer(pointer) {
                v.err(
                    format!("{base}.outputPointer"),
                    "outputPointer must not replace the whole state or write under reserved scheduler paths '/nodes' and '/_graph'",
                );
            }
        }
        if let Some(binding) = node.idempotency_key.as_ref() {
            self.check_binding(
                v,
                binding,
                &format!("{base}.idempotencyKey"),
                &node.node_id,
                false,
            );
            if matches!(binding, ValueBinding::State { .. }) {
                v.err(
                    format!("{base}.idempotencyKey"),
                    "idempotency keys cannot read mutable graph state",
                );
            }
        }

        match &node.kind {
            NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } => {
                v.nonempty(format!("{base}.toolName"), tool_name, "tool name");
                if tool_schema_hash
                    .as_deref()
                    .is_some_and(|h| h.trim().is_empty())
                {
                    v.err(
                        format!("{base}.toolSchemaHash"),
                        "tool schema hash must not be empty when provided",
                    );
                }
            }
            NodeKind::RestrictedAgent {
                prompt,
                allowed_tools,
                ..
            } => {
                v.nonempty(format!("{base}.prompt"), prompt, "agent prompt");
                if !allowed_tools.is_empty() {
                    v.err(
                        format!("{base}.allowedTools"),
                        "graph-native RestrictedAgent nodes must not invoke hidden tools",
                    );
                }
                if node.effect_class.is_write() {
                    v.err(
                        format!("{base}.effectClass"),
                        "RestrictedAgent nodes cannot hide write effects",
                    );
                }
            }
            NodeKind::Guard { predicate } => {
                check_control_safety(v, node, &base, "Guard");
                self.check_predicate(
                    v,
                    predicate,
                    &format!("{base}.predicate"),
                    &node.node_id,
                    false,
                );
                let out = outgoing.unwrap_or_default();
                if !terminals.contains(node.node_id.as_str()) {
                    if out.len() < 2 {
                        v.err(
                            format!("{base}.edges"),
                            "a non-terminal Guard must have at least two outgoing edges",
                        );
                    }
                    if !out.iter().any(|&i| {
                        matches!(self.def.edges[i].when, EdgeWhen::Predicate { .. })
                    }) {
                        v.err(
                            format!("{base}.edges"),
                            "a non-terminal Guard must have a predicate edge",
                        );
                    }
                }
            }
            NodeKind::Approval { prompt } => {
                v.nonempty(format!("{base}.prompt"), prompt, "approval prompt");
                check_control_safety(v, node, &base, "Approval");
            }
            NodeKind::OpaqueLegacy { adapter, .. } => {
                v.nonempty(format!("{base}.adapter"), adapter, "legacy adapter");
                if node.effect_class != EffectClass::NonIdempotentWrite {
                    v.err(
                        format!("{base}.effectClass"),
                        "OpaqueLegacy must declare at least NonIdempotentWrite because its nested effects are opaque",
                    );
                }
                if !node.effect_class.is_retry_safe() && node.retry_policy.max_attempts != 1 {
                    v.err(
                        format!("{base}.retryPolicy.maxAttempts"),
                        "OpaqueLegacy with non-idempotent effects cannot be retried automatically",
                    );
                }
            }
        }
    }

    fn check_predicate(
        &self,
        v: &mut Validator,
        predicate: &Predicate,
        path: &str,
        consumer: &str,
        allow_self: bool,
    ) {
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
                for (index, child) in predicates.iter().enumerate() {
                    self.check_predicate(
                        v,
                        child,
                        &format!("{path}.predicates[{index}]"),
                        consumer,
                        allow_self,
                    );
                }
            }
            Predicate::Not { predicate } => {
                self.check_predicate(
                    v,
                    predicate,
                    &format!("{path}.predicate"),
                    consumer,
                    allow_self,
                );
            }
        }
    }

    fn check_binding(
        &self,
        v: &mut Validator,
        binding: &ValueBinding,
        path: &str,
        consumer: &str,
        allow_self: bool,
    ) {
        match binding {
            ValueBinding::Literal { .. } => {}
            ValueBinding::Input { pointer } => v.pointer(format!("{path}.pointer"), pointer),
            ValueBinding::State { pointer } => {
                v.pointer(format!("{path}.pointer"), pointer);
                if is_reserved_state_pointer(pointer) {
                    v.err(
                        format!("{path}.pointer"),
                        "state bindings cannot read reserved '/nodes' or '/_graph' scheduler data; use nodeOutput for declared upstream outputs",
                    );
                }
            }
            ValueBinding::NodeOutput { node_id, pointer } => {
                v.nonempty(format!("{path}.nodeId"), node_id, "source node id");
                if !node_id.trim().is_empty() && !self.nodes.contains_key(node_id.as_str()) {
                    v.err(
                        format!("{path}.nodeId"),
                        format!("source node '{node_id}' does not exist"),
                    );
                }
                v.pointer(format!("{path}.pointer"), pointer);

                let producer = node_id.as_str();
                if !self.nodes.contains_key(producer) || !self.nodes.contains_key(consumer) {
                    return;
                }
                if producer == consumer {
                    if !allow_self {
                        v.err(
                            path,
                            format!(
                                "node output '{producer}' is not available while node '{consumer}' is executing"
                            ),
                        );
                    }
                    return;
                }
                if !reachable_from([producer], self.adj).contains(consumer) {
                    v.err(
                        path,
                        format!("node output '{producer}' must come from an upstream node of '{consumer}'"),
                    );
                    return;
                }
                if path_exists_avoiding(
                    &self.def.entry_node_id,
                    consumer,
                    producer,
                    self.adj,
                ) {
                    v.err(
                        path,
                        format!(
                            "node output '{producer}' is not guaranteed before '{consumer}'; its producer must appear on every path from the entry node"
                        ),
                    );
                }
                let on_failure_path = self.def.edges.iter().any(|edge| {
                    edge.from_node_id == producer
                        && matches!(edge.when, EdgeWhen::OnFailure { .. })
                        && (edge.to_node_id == consumer
                            || reachable_from([edge.to_node_id.as_str()], self.adj).contains(consumer))
                });
                if on_failure_path {
                    v.err(
                        path,
                        format!(
                            "node output '{producer}' may be absent because '{consumer}' is reachable from the producer's failure edge"
                        ),
                    );
                }
            }
        }
    }
}

fn check_retry(v: &mut Validator, node: &GraphNode, base: &str) {
    if node.retry_policy.max_attempts == 0 || node.retry_policy.max_attempts > MAX_NODE_ATTEMPTS {
        v.err(
            format!("{base}.retryPolicy.maxAttempts"),
            format!("maxAttempts must be between 1 and {MAX_NODE_ATTEMPTS}"),
        );
    }
    if node.retry_policy.initial_backoff_ms > MAX_RETRY_BACKOFF_MS {
        v.err(
            format!("{base}.retryPolicy.initialBackoffMs"),
            format!("initialBackoffMs cannot exceed {MAX_RETRY_BACKOFF_MS}"),
        );
    }
    if node
        .retry_policy
        .max_backoff_ms
        .is_some_and(|max| max > MAX_RETRY_BACKOFF_MS || max < node.retry_policy.initial_backoff_ms)
    {
        v.err(
            format!("{base}.retryPolicy.maxBackoffMs"),
            format!("maxBackoffMs must be between initialBackoffMs and {MAX_RETRY_BACKOFF_MS}"),
        );
    }
    if let Some(timeout) = node.timeout_ms {
        if timeout == 0 || timeout > MAX_NODE_TIMEOUT_MS {
            v.err(
                format!("{base}.timeoutMs"),
                format!("timeoutMs must be between 1 and {MAX_NODE_TIMEOUT_MS}"),
            );
        }
    }
    match node.effect_class {
        EffectClass::IdempotentWrite if node.idempotency_key.is_none() => v.err(
            format!("{base}.idempotencyKey"),
            "idempotent writes require a stable idempotency key binding",
        ),
        EffectClass::NonIdempotentWrite => {
            if node.retry_policy.max_attempts != 1 {
                v.err(
                    format!("{base}.retryPolicy.maxAttempts"),
                    "non-idempotent writes must use exactly one attempt",
                );
            }
            if node.idempotency_key.is_some() {
                v.err(
                    format!("{base}.idempotencyKey"),
                    "a node with an idempotency key must be classified idempotentWrite",
                );
            }
        }
        _ => {}
    }
}

fn check_control_safety(v: &mut Validator, node: &GraphNode, base: &str, kind: &str) {
    if node.effect_class != EffectClass::Pure {
        v.err(
            format!("{base}.effectClass"),
            format!("{kind} nodes must be pure"),
        );
    }
    if node.retry_policy.max_attempts != 1 {
        v.err(
            format!("{base}.retryPolicy.maxAttempts"),
            format!("{kind} nodes do not use retry attempts"),
        );
    }
    if node.timeout_ms.is_some() {
        v.err(
            format!("{base}.timeoutMs"),
            format!("{kind} nodes execute inside the scheduler and do not use dispatch timeouts"),
        );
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
        || left
            .strip_prefix(right)
            .is_some_and(|suffix| suffix.starts_with('/'))
        || right
            .strip_prefix(left)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn contains_cycle(adj: &HashMap<&str, Vec<&str>>, incoming: &HashMap<&str, usize>) -> bool {
    let mut indegree = incoming.clone();
    let mut queue: VecDeque<&str> = indegree
        .iter()
        .filter_map(|(&node, &degree)| (degree == 0).then_some(node))
        .collect();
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

fn path_exists_avoiding(
    from: &str,
    to: &str,
    excluded: &str,
    adj: &HashMap<&str, Vec<&str>>,
) -> bool {
    if from == excluded {
        return false;
    }
    let mut queue = VecDeque::from([from]);
    let mut visited = HashSet::new();
    while let Some(node) = queue.pop_front() {
        if node == excluded || !visited.insert(node) {
            continue;
        }
        if node == to {
            return true;
        }
        if let Some(targets) = adj.get(node) {
            queue.extend(targets.iter().copied().filter(|&target| target != excluded));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use super::super::model::{GraphEdge, GraphLimits, NodeInputBinding, RetryPolicy};

    fn tool_node(id: &str) -> GraphNode {
        GraphNode {
            node_id: id.to_string(),
            kind: NodeKind::Tool {
                tool_name: "read".to_string(),
                tool_schema_hash: None,
            },
            effect_class: EffectClass::ReadOnly,
            input_bindings: Vec::new(),
            output_pointer: Some(format!("/{id}")),
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
        }
    }

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge {
            edge_id: id.to_string(),
            from_node_id: from.to_string(),
            to_node_id: to.to_string(),
            when: EdgeWhen::Always,
        }
    }

    fn linear_graph() -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "linear".to_string(),
            entry_node_id: "start".to_string(),
            terminal_node_ids: vec!["finish".to_string()],
            nodes: vec![tool_node("start"), tool_node("finish")],
            edges: vec![edge("start-finish", "start", "finish")],
            limits: GraphLimits::default(),
        }
    }

    fn has_error(errors: &GraphValidationErrors, needle: &str) -> bool {
        errors
            .errors
            .iter()
            .any(|e| e.path.contains(needle) || e.message.contains(needle))
    }

    #[test]
    fn validates_topology_cycles_and_limits() {
        validate_graph(&linear_graph()).unwrap();

        let mut bad = linear_graph();
        bad.nodes.push(tool_node("start"));
        bad.nodes.push(tool_node("orphan"));
        bad.edges.push(edge("dangling", "missing", "finish"));
        bad.edges.push(edge("finish-start", "finish", "start"));
        bad.limits.max_nodes = MAX_GRAPH_NODES + 1;
        bad.limits.max_fanout = MAX_GRAPH_FANOUT + 1;
        bad.limits.max_replans = MAX_GRAPH_REPLANS + 1;

        let errors = validate_graph(&bad).unwrap_err();
        for needle in [
            "duplicate node id",
            "does not exist",
            "not reachable from the entry",
            "must not have outgoing edges",
            "must be acyclic",
            "limits.maxNodes",
            "limits.maxFanout",
            "limits.maxReplans",
        ] {
            assert!(has_error(&errors, needle), "missing '{needle}' in {errors}");
        }

        let mut fanout = linear_graph();
        fanout.limits.max_fanout = 1;
        fanout.nodes.push(tool_node("extra"));
        fanout.edges.push(edge("start-extra", "start", "extra"));
        fanout.edges.push(edge("extra-finish", "extra", "finish"));
        assert!(has_error(&validate_graph(&fanout).unwrap_err(), "exceeding maxFanout"));
    }

    #[test]
    fn validates_pointers_overlaps_and_reserved_state() {
        assert!(is_valid_json_pointer(""));
        assert!(is_valid_json_pointer("/a~0b/~1"));
        assert!(!is_valid_json_pointer("a"));
        assert!(!is_valid_json_pointer("/a~2"));

        let mut g = linear_graph();
        g.nodes[0].input_bindings = vec![
            NodeInputBinding {
                target_pointer: "/items".to_string(),
                value: ValueBinding::Literal { value: json!([]) },
            },
            NodeInputBinding {
                target_pointer: "/items/0".to_string(),
                value: ValueBinding::State {
                    pointer: "/nodes/finish".to_string(),
                },
            },
        ];
        g.nodes[0].output_pointer = Some("/_graph/edgeDecisions/fake".to_string());
        let errors = validate_graph(&g).unwrap_err();
        assert!(has_error(&errors, "overlaps target"));
        assert!(has_error(&errors, "scheduler data"));
        assert!(has_error(&errors, "reserved scheduler paths"));

        let mut cap = linear_graph();
        cap.nodes[0].input_bindings = (0..=MAX_NODE_INPUT_BINDINGS)
            .map(|i| NodeInputBinding {
                target_pointer: format!("/v-{i}"),
                value: ValueBinding::Literal { value: json!(i) },
            })
            .collect();
        assert!(has_error(&validate_graph(&cap).unwrap_err(), ".inputBindings"));
    }

    #[test]
    fn validates_dominance_and_failure_edge_dataflow() {
        let mut ok = linear_graph();
        ok.nodes[1].input_bindings.push(NodeInputBinding {
            target_pointer: "/value".to_string(),
            value: ValueBinding::NodeOutput {
                node_id: "start".to_string(),
                pointer: String::new(),
            },
        });
        validate_graph(&ok).unwrap();

        let binding = vec![NodeInputBinding {
            target_pointer: "/value".to_string(),
            value: ValueBinding::NodeOutput {
                node_id: "producer".to_string(),
                pointer: String::new(),
            },
        }];
        let mut alternate = GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "alternate".to_string(),
            entry_node_id: "entry".to_string(),
            terminal_node_ids: vec!["consumer".to_string()],
            nodes: vec![
                tool_node("entry"),
                tool_node("producer"),
                tool_node("alternate"),
                tool_node("consumer"),
            ],
            edges: vec![
                edge("entry-producer", "entry", "producer"),
                GraphEdge {
                    edge_id: "entry-alternate".to_string(),
                    from_node_id: "entry".to_string(),
                    to_node_id: "alternate".to_string(),
                    when: EdgeWhen::Predicate {
                        predicate: Predicate::Truthy {
                            value: ValueBinding::Literal { value: json!(true) },
                        },
                    },
                },
                edge("producer-consumer", "producer", "consumer"),
                edge("alternate-consumer", "alternate", "consumer"),
            ],
            limits: GraphLimits::default(),
        };
        alternate.nodes[3].input_bindings = binding.clone();
        assert!(has_error(
            &validate_graph(&alternate).unwrap_err(),
            "must appear on every path from the entry node"
        ));

        let mut failure_path = GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "failure".to_string(),
            entry_node_id: "entry".to_string(),
            terminal_node_ids: vec!["consumer".to_string()],
            nodes: vec![
                tool_node("entry"),
                tool_node("producer"),
                tool_node("success"),
                tool_node("consumer"),
            ],
            edges: vec![
                edge("entry-producer", "entry", "producer"),
                edge("producer-success", "producer", "success"),
                GraphEdge {
                    edge_id: "producer-failure".to_string(),
                    from_node_id: "producer".to_string(),
                    to_node_id: "consumer".to_string(),
                    when: EdgeWhen::OnFailure {
                        error_codes: Vec::new(),
                    },
                },
                edge("success-consumer", "success", "consumer"),
            ],
            limits: GraphLimits::default(),
        };
        failure_path.nodes[3].input_bindings = binding;
        assert!(has_error(
            &validate_graph(&failure_path).unwrap_err(),
            "reachable from the producer's failure edge"
        ));
    }

    #[test]
    fn enforces_retry_effect_and_node_kind_safety() {
        let mut g = linear_graph();
        g.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        g.nodes[0].retry_policy.max_attempts = 2;
        g.nodes[1].effect_class = EffectClass::IdempotentWrite;
        let errors = validate_graph(&g).unwrap_err();
        assert!(has_error(&errors, "idempotencyKey"));
        assert!(has_error(&errors, "non-idempotent writes"));

        let mut restricted = linear_graph();
        restricted.nodes[0].kind = NodeKind::RestrictedAgent {
            prompt: "Plan".to_string(),
            allowed_tools: vec!["read".to_string()],
            output_schema: Some(json!({"type": "object"})),
        };
        assert!(has_error(
            &validate_graph(&restricted).unwrap_err(),
            "allowedTools"
        ));

        let mut opaque = linear_graph();
        opaque.nodes[0].kind = NodeKind::OpaqueLegacy {
            adapter: "agent".to_string(),
            config: json!({"kind": "agent", "prompt": "work"}),
        };
        opaque.nodes[0].effect_class = EffectClass::Pure;
        assert!(has_error(&validate_graph(&opaque).unwrap_err(), "effectClass"));
        opaque.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        validate_graph(&opaque).unwrap();
    }
}
