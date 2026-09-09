use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

use super::model::{
    EdgeWhen, EffectClass, GraphDefinition, GraphNode, NodeKind, PlanRevision, PlanRevisionReason,
    Predicate, TemplateCandidate, ValueBinding, WorkflowTemplateVersion, GRAPH_SCHEMA_VERSION,
};

pub(crate) const MAX_NODE_ATTEMPTS: u32 = 8;
pub(crate) const MAX_RETRY_BACKOFF_MS: u64 = 5 * 60 * 1_000;
pub(crate) const MAX_NODE_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1_000;
pub(crate) const MAX_NODE_INPUT_BINDINGS: usize = 64;
pub(crate) const MAX_GRAPH_DEFINITION_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_GRAPH_NODES: usize = 128;
pub(crate) const MAX_GRAPH_FANOUT: usize = 16;
pub(crate) const MAX_GRAPH_SUBGRAPH_DEPTH: usize = 4;
pub(crate) const MAX_GRAPH_REPLANS: u32 = 2;
const MAX_JSON_POINTER_BYTES: usize = 4_096;
const MAX_JSON_POINTER_SEGMENTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphValidationCode {
    Empty,
    Duplicate,
    MissingReference,
    InvalidPointer,
    InvalidLimit,
    LimitExceeded,
    InvalidTopology,
    Cycle,
    InvalidBinding,
    InvalidNodeKind,
    UnsafeRetry,
    InvalidRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphValidationError {
    pub code: GraphValidationCode,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphValidationErrors {
    pub errors: Vec<GraphValidationError>,
}

impl GraphValidationErrors {
    pub fn contains_code(&self, code: GraphValidationCode) -> bool {
        self.errors.iter().any(|error| error.code == code)
    }
}

impl fmt::Display for GraphValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.errors.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{}: {}", error.path, error.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for GraphValidationErrors {}

pub struct GraphValidator;

impl GraphValidator {
    pub fn validate(definition: &GraphDefinition) -> Result<(), GraphValidationErrors> {
        validate_graph(definition)
    }

    /// Validate a definition that is being entered at `subgraph_depth`.
    ///
    /// A caller resolving `Subgraph` nodes recursively should increment this
    /// value for the referenced definition.
    pub fn validate_at_subgraph_depth(
        definition: &GraphDefinition,
        subgraph_depth: usize,
    ) -> Result<(), GraphValidationErrors> {
        validate_graph_at_subgraph_depth(definition, subgraph_depth)
    }
}

pub fn validate_graph(definition: &GraphDefinition) -> Result<(), GraphValidationErrors> {
    validate_graph_at_subgraph_depth(definition, 0)
}

pub fn validate_graph_at_subgraph_depth(
    definition: &GraphDefinition,
    subgraph_depth: usize,
) -> Result<(), GraphValidationErrors> {
    let mut errors = Vec::new();

    validate_schema_version(
        definition.schema_version,
        "schemaVersion",
        "graph definition",
        &mut errors,
    );
    require_nonempty(&mut errors, "graphId", &definition.graph_id, "graph id");
    validate_limits(definition, subgraph_depth, &mut errors);
    if serde_json::to_vec(definition)
        .is_ok_and(|encoded| encoded.len() > MAX_GRAPH_DEFINITION_BYTES)
    {
        push(
            &mut errors,
            GraphValidationCode::LimitExceeded,
            "graph",
            format!("serialized graph exceeds the maximum of {MAX_GRAPH_DEFINITION_BYTES} bytes"),
        );
    }

    if definition.nodes.is_empty() {
        push(
            &mut errors,
            GraphValidationCode::Empty,
            "nodes",
            "graph must contain at least one node",
        );
    }
    if definition.nodes.len() > definition.limits.max_nodes {
        push(
            &mut errors,
            GraphValidationCode::LimitExceeded,
            "nodes",
            format!(
                "graph has {} nodes, exceeding maxNodes {}",
                definition.nodes.len(),
                definition.limits.max_nodes
            ),
        );
    }

    let mut nodes = HashMap::<String, &GraphNode>::new();
    for (index, node) in definition.nodes.iter().enumerate() {
        let path = format!("nodes[{index}].nodeId");
        if node.node_id.trim().is_empty() {
            push(
                &mut errors,
                GraphValidationCode::Empty,
                path,
                "node id must not be empty",
            );
            continue;
        }
        if nodes.insert(node.node_id.clone(), node).is_some() {
            push(
                &mut errors,
                GraphValidationCode::Duplicate,
                path,
                format!("duplicate node id '{}'", node.node_id),
            );
        }
    }

    require_nonempty(
        &mut errors,
        "entryNodeId",
        &definition.entry_node_id,
        "entry node id",
    );
    if !definition.entry_node_id.trim().is_empty() && !nodes.contains_key(&definition.entry_node_id)
    {
        push(
            &mut errors,
            GraphValidationCode::MissingReference,
            "entryNodeId",
            format!("entry node '{}' does not exist", definition.entry_node_id),
        );
    }

    if definition.terminal_node_ids.is_empty() {
        push(
            &mut errors,
            GraphValidationCode::Empty,
            "terminalNodeIds",
            "graph must declare at least one terminal node",
        );
    }
    let mut terminal_ids = HashSet::new();
    for (index, terminal) in definition.terminal_node_ids.iter().enumerate() {
        let path = format!("terminalNodeIds[{index}]");
        if terminal.trim().is_empty() {
            push(
                &mut errors,
                GraphValidationCode::Empty,
                path,
                "terminal node id must not be empty",
            );
        } else if !terminal_ids.insert(terminal.clone()) {
            push(
                &mut errors,
                GraphValidationCode::Duplicate,
                path,
                format!("duplicate terminal node id '{terminal}'"),
            );
        } else if !nodes.contains_key(terminal) {
            push(
                &mut errors,
                GraphValidationCode::MissingReference,
                path,
                format!("terminal node '{terminal}' does not exist"),
            );
        }
    }

    let mut adjacency = nodes
        .keys()
        .map(|node_id| (node_id.clone(), Vec::<String>::new()))
        .collect::<HashMap<_, _>>();
    let mut reverse = adjacency.clone();
    let mut incoming_count = nodes
        .keys()
        .map(|node_id| (node_id.clone(), 0_usize))
        .collect::<HashMap<_, _>>();
    let mut edges_by_source = HashMap::<String, Vec<usize>>::new();
    let mut edge_ids = HashSet::new();

    for (index, edge) in definition.edges.iter().enumerate() {
        let base = format!("edges[{index}]");
        require_nonempty(
            &mut errors,
            format!("{base}.edgeId"),
            &edge.edge_id,
            "edge id",
        );
        if !edge.edge_id.trim().is_empty() && !edge_ids.insert(edge.edge_id.clone()) {
            push(
                &mut errors,
                GraphValidationCode::Duplicate,
                format!("{base}.edgeId"),
                format!("duplicate edge id '{}'", edge.edge_id),
            );
        }

        let from_exists = nodes.contains_key(&edge.from_node_id);
        let to_exists = nodes.contains_key(&edge.to_node_id);
        if !from_exists {
            push(
                &mut errors,
                GraphValidationCode::MissingReference,
                format!("{base}.fromNodeId"),
                format!("source node '{}' does not exist", edge.from_node_id),
            );
        }
        if !to_exists {
            push(
                &mut errors,
                GraphValidationCode::MissingReference,
                format!("{base}.toNodeId"),
                format!("target node '{}' does not exist", edge.to_node_id),
            );
        }

        if from_exists && to_exists {
            adjacency
                .get_mut(&edge.from_node_id)
                .expect("known source")
                .push(edge.to_node_id.clone());
            reverse
                .get_mut(&edge.to_node_id)
                .expect("known target")
                .push(edge.from_node_id.clone());
            *incoming_count
                .get_mut(&edge.to_node_id)
                .expect("known target") += 1;
            edges_by_source
                .entry(edge.from_node_id.clone())
                .or_default()
                .push(index);
        }
    }
    for (index, edge) in definition.edges.iter().enumerate() {
        validate_edge_condition(edge, index, &nodes, &adjacency, &mut errors);
    }

    for (source, targets) in &adjacency {
        if targets.len() > definition.limits.max_fanout {
            push(
                &mut errors,
                GraphValidationCode::LimitExceeded,
                format!("nodes[{source}].fanout"),
                format!(
                    "node '{source}' has fanout {}, exceeding maxFanout {}",
                    targets.len(),
                    definition.limits.max_fanout
                ),
            );
        }
        let always_edges = edges_by_source
            .get(source)
            .into_iter()
            .flatten()
            .filter(|index| matches!(&definition.edges[**index].when, EdgeWhen::Always))
            .count();
        if always_edges > 1 {
            push(
                &mut errors,
                GraphValidationCode::InvalidTopology,
                format!("nodes[{source}].edges"),
                "a node may have at most one unconditional outgoing edge",
            );
        }
    }

    for terminal in &terminal_ids {
        if adjacency
            .get(terminal)
            .is_some_and(|targets| !targets.is_empty())
        {
            push(
                &mut errors,
                GraphValidationCode::InvalidTopology,
                format!("terminalNodeIds[{terminal}]"),
                format!("terminal node '{terminal}' must not have outgoing edges"),
            );
        }
    }

    for (index, node) in definition.nodes.iter().enumerate() {
        validate_node(
            definition,
            node,
            index,
            &nodes,
            &adjacency,
            incoming_count.get(&node.node_id).copied().unwrap_or(0),
            edges_by_source.get(&node.node_id).map(Vec::as_slice),
            &mut errors,
        );
    }
    validate_node_output_availability(definition, &nodes, &adjacency, &mut errors);

    if nodes.contains_key(&definition.entry_node_id) {
        let reachable = reachable_from(&definition.entry_node_id, &adjacency);
        for node_id in nodes.keys() {
            if !reachable.contains(node_id) {
                push(
                    &mut errors,
                    GraphValidationCode::InvalidTopology,
                    format!("nodes[{node_id}]"),
                    format!("node '{node_id}' is not reachable from the entry node"),
                );
            }
        }
    }

    let can_reach_terminal = reachable_from_many(terminal_ids.iter(), &reverse);
    for node_id in nodes.keys() {
        if !can_reach_terminal.contains(node_id) {
            push(
                &mut errors,
                GraphValidationCode::InvalidTopology,
                format!("nodes[{node_id}]"),
                format!("node '{node_id}' cannot reach a terminal node"),
            );
        }
    }

    if contains_cycle(&adjacency, &incoming_count) {
        push(
            &mut errors,
            GraphValidationCode::Cycle,
            "edges",
            "graph must be acyclic; use retryPolicy instead of retry edges",
        );
    }

    finish(errors)
}

pub fn validate_plan_revision(revision: &PlanRevision) -> Result<(), GraphValidationErrors> {
    let mut errors = validate_graph(&revision.graph)
        .err()
        .map_or_else(Vec::new, |errors| errors.errors);
    validate_schema_version(
        revision.schema_version,
        "schemaVersion",
        "plan revision",
        &mut errors,
    );

    require_nonempty(&mut errors, "runId", &revision.run_id, "run id");
    require_nonempty(
        &mut errors,
        "contentHash",
        &revision.content_hash,
        "content hash",
    );
    if revision.revision == 0 {
        push(
            &mut errors,
            GraphValidationCode::InvalidRevision,
            "revision",
            "plan revision must be at least 1",
        );
    }
    match &revision.reason {
        PlanRevisionReason::Initial => {
            if revision.revision != 1 || revision.parent_revision.is_some() {
                push(
                    &mut errors,
                    GraphValidationCode::InvalidRevision,
                    "parentRevision",
                    "an initial plan must be revision 1 without a parent",
                );
            }
        }
        PlanRevisionReason::Fallback { failed_node_id } => {
            validate_derived_revision(revision, failed_node_id, None, &mut errors);
        }
        PlanRevisionReason::Replan {
            failed_node_id,
            explanation,
        } => {
            validate_derived_revision(revision, failed_node_id, Some(explanation), &mut errors);
        }
        PlanRevisionReason::ContextChange { cause, explanation } => {
            let identity = match cause {
                super::model::ReplanCause::ExecutionFailure { node_id, .. } => node_id.as_str(),
                super::model::ReplanCause::NewEvidence { execution_id, .. } => {
                    execution_id.as_str()
                }
                super::model::ReplanCause::UserConstraints { .. } => "user constraints",
            };
            validate_derived_revision(revision, identity, Some(explanation), &mut errors);
        }
    }
    finish(errors)
}

pub fn validate_template_candidate(
    candidate: &TemplateCandidate,
) -> Result<(), GraphValidationErrors> {
    let mut errors = validate_graph(&candidate.proposed_graph)
        .err()
        .map_or_else(Vec::new, |errors| errors.errors);
    validate_schema_version(
        candidate.schema_version,
        "schemaVersion",
        "template candidate",
        &mut errors,
    );
    require_nonempty(
        &mut errors,
        "candidateId",
        &candidate.candidate_id,
        "candidate id",
    );
    require_nonempty(&mut errors, "intent", &candidate.intent, "intent");
    if candidate.revision == 0 {
        push(
            &mut errors,
            GraphValidationCode::InvalidRevision,
            "revision",
            "candidate revision must be at least 1",
        );
    }
    if candidate.origin_run_ids.is_empty() {
        push(
            &mut errors,
            GraphValidationCode::Empty,
            "originRunIds",
            "candidate must cite at least one originating run",
        );
    }

    finish(errors)
}

pub fn validate_template_version(
    template: &WorkflowTemplateVersion,
) -> Result<(), GraphValidationErrors> {
    let mut errors = validate_graph(&template.graph)
        .err()
        .map_or_else(Vec::new, |errors| errors.errors);
    validate_schema_version(
        template.schema_version,
        "schemaVersion",
        "workflow template version",
        &mut errors,
    );
    require_nonempty(
        &mut errors,
        "templateId",
        &template.template_id,
        "template id",
    );
    require_nonempty(&mut errors, "name", &template.name, "template name");
    require_nonempty(&mut errors, "intent", &template.intent, "intent");
    require_nonempty(
        &mut errors,
        "originCandidateId",
        &template.origin_candidate_id,
        "origin candidate id",
    );
    require_nonempty(
        &mut errors,
        "contentHash",
        &template.content_hash,
        "content hash",
    );

    if template.version == 0 {
        push(
            &mut errors,
            GraphValidationCode::InvalidRevision,
            "version",
            "template version must be at least 1",
        );
    }
    finish(errors)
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

fn validate_limits(
    definition: &GraphDefinition,
    subgraph_depth: usize,
    errors: &mut Vec<GraphValidationError>,
) {
    if definition.limits.max_nodes == 0 {
        push(
            errors,
            GraphValidationCode::InvalidLimit,
            "limits.maxNodes",
            "maxNodes must be greater than zero",
        );
    } else if definition.limits.max_nodes > MAX_GRAPH_NODES {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            "limits.maxNodes",
            format!("maxNodes cannot exceed {MAX_GRAPH_NODES}"),
        );
    }
    if definition.limits.max_fanout == 0 {
        push(
            errors,
            GraphValidationCode::InvalidLimit,
            "limits.maxFanout",
            "maxFanout must be greater than zero",
        );
    } else if definition.limits.max_fanout > MAX_GRAPH_FANOUT {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            "limits.maxFanout",
            format!("maxFanout cannot exceed {MAX_GRAPH_FANOUT}"),
        );
    }
    if definition.limits.max_subgraph_depth == 0 {
        push(
            errors,
            GraphValidationCode::InvalidLimit,
            "limits.maxSubgraphDepth",
            "maxSubgraphDepth must be greater than zero",
        );
    } else if definition.limits.max_subgraph_depth > MAX_GRAPH_SUBGRAPH_DEPTH {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            "limits.maxSubgraphDepth",
            format!("maxSubgraphDepth cannot exceed {MAX_GRAPH_SUBGRAPH_DEPTH}"),
        );
    }
    if definition.limits.max_replans > MAX_GRAPH_REPLANS {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            "limits.maxReplans",
            format!("maxReplans cannot exceed {MAX_GRAPH_REPLANS}"),
        );
    }
    if subgraph_depth > definition.limits.max_subgraph_depth {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            "limits.maxSubgraphDepth",
            format!(
                "subgraph depth {subgraph_depth} exceeds maxSubgraphDepth {}",
                definition.limits.max_subgraph_depth
            ),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_node(
    definition: &GraphDefinition,
    node: &GraphNode,
    index: usize,
    nodes: &HashMap<String, &GraphNode>,
    adjacency: &HashMap<String, Vec<String>>,
    incoming_count: usize,
    outgoing_edges: Option<&[usize]>,
    errors: &mut Vec<GraphValidationError>,
) {
    let base = format!("nodes[{index}]");
    validate_retry(node, &base, errors);
    if node.input_bindings.len() > MAX_NODE_INPUT_BINDINGS {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            format!("{base}.inputBindings"),
            format!(
                "node has {} input bindings, exceeding the maximum of \
                 {MAX_NODE_INPUT_BINDINGS}",
                node.input_bindings.len()
            ),
        );
    }

    if let Some(timeout) = node.timeout_ms {
        if timeout == 0 {
            push(
                errors,
                GraphValidationCode::InvalidLimit,
                format!("{base}.timeoutMs"),
                "timeoutMs must be greater than zero",
            );
        } else if timeout > MAX_NODE_TIMEOUT_MS {
            push(
                errors,
                GraphValidationCode::LimitExceeded,
                format!("{base}.timeoutMs"),
                format!("timeoutMs cannot exceed {MAX_NODE_TIMEOUT_MS}"),
            );
        }
    }

    let mut targets = HashSet::new();
    for (binding_index, binding) in node.input_bindings.iter().enumerate() {
        let binding_base = format!("{base}.inputBindings[{binding_index}]");
        validate_pointer(
            errors,
            format!("{binding_base}.targetPointer"),
            &binding.target_pointer,
        );
        if !targets.insert(binding.target_pointer.clone()) {
            push(
                errors,
                GraphValidationCode::Duplicate,
                format!("{binding_base}.targetPointer"),
                format!("duplicate input target '{}'", binding.target_pointer),
            );
        } else if let Some(overlap) = targets
            .iter()
            .find(|other| {
                other.as_str() != binding.target_pointer
                    && pointers_overlap(other, &binding.target_pointer)
            })
            .cloned()
        {
            push(
                errors,
                GraphValidationCode::InvalidBinding,
                format!("{binding_base}.targetPointer"),
                format!(
                    "input target '{}' overlaps target '{overlap}'; bindings must write \
                     disjoint locations",
                    binding.target_pointer
                ),
            );
        }
        validate_binding(
            &binding.value,
            format!("{binding_base}.value"),
            nodes,
            Some(&node.node_id),
            adjacency,
            errors,
        );
    }
    validate_expansion_consumer(definition, node, &base, nodes, errors);
    if let Some(pointer) = node.output_pointer.as_deref() {
        validate_pointer(errors, format!("{base}.outputPointer"), pointer);
        if pointer.is_empty()
            || pointer == "/nodes"
            || pointer.starts_with("/nodes/")
            || pointer == "/_graph"
            || pointer.starts_with("/_graph/")
        {
            push(
                errors,
                GraphValidationCode::InvalidPointer,
                format!("{base}.outputPointer"),
                "outputPointer must not replace the whole state or write under reserved \
                 scheduler paths '/nodes' and '/_graph'",
            );
        }
    }
    if let Some(binding) = node.idempotency_key.as_ref() {
        validate_binding(
            binding,
            format!("{base}.idempotencyKey"),
            nodes,
            Some(&node.node_id),
            adjacency,
            errors,
        );
        if matches!(binding, ValueBinding::State { .. }) {
            push(
                errors,
                GraphValidationCode::UnsafeRetry,
                format!("{base}.idempotencyKey"),
                "idempotency keys cannot read mutable graph state",
            );
        }
    }
    if let Some(predicate) = node.postcondition.as_ref() {
        validate_predicate(
            predicate,
            format!("{base}.postcondition"),
            nodes,
            Some(&node.node_id),
            adjacency,
            errors,
        );
    }

    let mut permissions = HashSet::new();
    for (permission_index, permission) in node.required_permissions.iter().enumerate() {
        let path = format!("{base}.requiredPermissions[{permission_index}]");
        if permission.trim().is_empty() {
            push(
                errors,
                GraphValidationCode::Empty,
                path,
                "permission must not be empty",
            );
        } else if !permissions.insert(permission) {
            push(
                errors,
                GraphValidationCode::Duplicate,
                path,
                format!("duplicate permission '{permission}'"),
            );
        }
    }

    match &node.kind {
        NodeKind::Tool {
            tool_name,
            tool_schema_hash,
        } => {
            require_nonempty(errors, format!("{base}.toolName"), tool_name, "tool name");
            if tool_schema_hash
                .as_deref()
                .is_some_and(|hash| hash.trim().is_empty())
            {
                push(
                    errors,
                    GraphValidationCode::Empty,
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
            require_nonempty(errors, format!("{base}.prompt"), prompt, "agent prompt");
            if !allowed_tools.is_empty() {
                push(
                    errors,
                    GraphValidationCode::InvalidNodeKind,
                    format!("{base}.allowedTools"),
                    "graph-native RestrictedAgent nodes must not invoke hidden tools",
                );
            }
            if node.effect_class.is_write() {
                push(
                    errors,
                    GraphValidationCode::InvalidNodeKind,
                    format!("{base}.effectClass"),
                    "RestrictedAgent nodes cannot hide write effects",
                );
            }
        }
        NodeKind::Guard { predicate } => {
            require_control_node_safety(node, &base, "Guard", errors);
            validate_predicate(
                predicate,
                format!("{base}.predicate"),
                nodes,
                Some(&node.node_id),
                adjacency,
                errors,
            );
            let outgoing = outgoing_edges.unwrap_or_default();
            if !definition.terminal_node_ids.contains(&node.node_id) && outgoing.len() < 2 {
                push(
                    errors,
                    GraphValidationCode::InvalidTopology,
                    format!("{base}.edges"),
                    "a non-terminal Guard must have at least two outgoing edges",
                );
            }
            if !outgoing.iter().any(|edge_index| {
                matches!(
                    &definition.edges[*edge_index].when,
                    EdgeWhen::Predicate { .. }
                )
            }) && !definition.terminal_node_ids.contains(&node.node_id)
            {
                push(
                    errors,
                    GraphValidationCode::InvalidTopology,
                    format!("{base}.edges"),
                    "a non-terminal Guard must have a predicate edge",
                );
            }
        }
        NodeKind::Approval { prompt } => {
            require_nonempty(errors, format!("{base}.prompt"), prompt, "approval prompt");
            require_control_node_safety(node, &base, "Approval", errors);
        }
        NodeKind::Expand {
            items,
            item_name,
            max_items,
        } => {
            require_control_node_safety(node, &base, "Expand", errors);
            require_nonempty(
                errors,
                format!("{base}.itemName"),
                item_name,
                "expansion item name",
            );
            validate_binding(
                items,
                format!("{base}.items"),
                nodes,
                Some(&node.node_id),
                adjacency,
                errors,
            );
            if *max_items == 0 || *max_items > definition.limits.max_fanout {
                push(
                    errors,
                    GraphValidationCode::LimitExceeded,
                    format!("{base}.maxItems"),
                    format!(
                        "maxItems must be between 1 and maxFanout {}",
                        definition.limits.max_fanout
                    ),
                );
            }
        }
        NodeKind::Join { .. } => {
            require_control_node_safety(node, &base, "Join", errors);
            if incoming_count < 2 {
                push(
                    errors,
                    GraphValidationCode::InvalidTopology,
                    format!("{base}.kind"),
                    "Join nodes require at least two incoming edges",
                );
            }
        }
        NodeKind::Subgraph {
            template_id,
            version,
        } => {
            require_nonempty(
                errors,
                format!("{base}.templateId"),
                template_id,
                "subgraph template id",
            );
            if *version == 0 {
                push(
                    errors,
                    GraphValidationCode::InvalidRevision,
                    format!("{base}.version"),
                    "subgraph template version must be at least 1",
                );
            }
            require_opaque_effect_safety(
                node,
                &base,
                "Subgraph",
                EffectClass::NonIdempotentWrite,
                errors,
            );
        }
        NodeKind::OpaqueLegacy { adapter, config } => {
            require_nonempty(errors, format!("{base}.adapter"), adapter, "legacy adapter");
            require_opaque_effect_safety(
                node,
                &base,
                "OpaqueLegacy",
                opaque_legacy_minimum_effect(adapter, config),
                errors,
            );
        }
    }
}

fn require_opaque_effect_safety(
    node: &GraphNode,
    base: &str,
    label: &str,
    minimum_effect: EffectClass,
    errors: &mut Vec<GraphValidationError>,
) {
    if effect_risk(node.effect_class) < effect_risk(minimum_effect) {
        push(
            errors,
            GraphValidationCode::InvalidNodeKind,
            format!("{base}.effectClass"),
            format!(
                "{label} must declare at least {minimum_effect:?} because its nested effects are opaque"
            ),
        );
    }
    if !node.effect_class.is_retry_safe() && node.retry_policy.max_attempts != 1 {
        push(
            errors,
            GraphValidationCode::UnsafeRetry,
            format!("{base}.retryPolicy.maxAttempts"),
            format!("{label} with non-idempotent effects cannot be retried automatically"),
        );
    }
}

fn opaque_legacy_minimum_effect(adapter: &str, config: &serde_json::Value) -> EffectClass {
    match adapter {
        "memorySearch" => EffectClass::ReadOnly,
        "httpFetch"
            if config
                .get("step")
                .unwrap_or(config)
                .get("method")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|method| method.eq_ignore_ascii_case("GET")) =>
        {
            EffectClass::ReadOnly
        }
        _ => EffectClass::NonIdempotentWrite,
    }
}

const fn effect_risk(effect: EffectClass) -> u8 {
    match effect {
        EffectClass::Pure => 0,
        EffectClass::ReadOnly => 1,
        EffectClass::IdempotentWrite => 2,
        EffectClass::NonIdempotentWrite => 3,
    }
}

fn validate_expansion_consumer(
    definition: &GraphDefinition,
    node: &GraphNode,
    base: &str,
    nodes: &HashMap<String, &GraphNode>,
    errors: &mut Vec<GraphValidationError>,
) {
    let item_names = node
        .input_bindings
        .iter()
        .filter_map(|binding| match &binding.value {
            ValueBinding::ExpansionItem { item_name, .. } => Some(item_name.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    if item_names.is_empty() {
        return;
    }

    if !matches!(
        node.kind,
        NodeKind::Tool { .. } | NodeKind::RestrictedAgent { .. } | NodeKind::OpaqueLegacy { .. }
    ) {
        push(
            errors,
            GraphValidationCode::InvalidNodeKind,
            format!("{base}.kind"),
            "expansion items may only be consumed by executable leaf nodes",
        );
    }
    if item_names.len() > 1 {
        push(
            errors,
            GraphValidationCode::InvalidBinding,
            format!("{base}.inputBindings"),
            "one node cannot consume multiple expansion item names",
        );
        return;
    }

    let incoming = definition
        .edges
        .iter()
        .filter(|edge| edge.to_node_id == node.node_id)
        .collect::<Vec<_>>();
    if incoming.len() != 1 {
        push(
            errors,
            GraphValidationCode::InvalidBinding,
            format!("{base}.inputBindings"),
            "an expansion consumer must have exactly one incoming edge",
        );
        return;
    }

    let requested_name = *item_names.iter().next().expect("non-empty item names");
    let Some(source) = nodes.get(&incoming[0].from_node_id) else {
        return;
    };
    match &source.kind {
        NodeKind::Expand { item_name, .. } if item_name == requested_name => {}
        NodeKind::Expand { item_name, .. } => push(
            errors,
            GraphValidationCode::InvalidBinding,
            format!("{base}.inputBindings"),
            format!(
                "expansion consumer requests item '{requested_name}', but its source expands '{item_name}'"
            ),
        ),
        _ => push(
            errors,
            GraphValidationCode::InvalidBinding,
            format!("{base}.inputBindings"),
            "an ExpansionItem binding must be fed directly by an Expand node",
        ),
    }
}

fn validate_retry(node: &GraphNode, base: &str, errors: &mut Vec<GraphValidationError>) {
    if node.retry_policy.max_attempts == 0 {
        push(
            errors,
            GraphValidationCode::InvalidLimit,
            format!("{base}.retryPolicy.maxAttempts"),
            "maxAttempts must be at least 1",
        );
    } else if node.retry_policy.max_attempts > MAX_NODE_ATTEMPTS {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            format!("{base}.retryPolicy.maxAttempts"),
            format!("maxAttempts cannot exceed {MAX_NODE_ATTEMPTS}"),
        );
    }
    if node.retry_policy.initial_backoff_ms > MAX_RETRY_BACKOFF_MS {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            format!("{base}.retryPolicy.initialBackoffMs"),
            format!("initialBackoffMs cannot exceed {MAX_RETRY_BACKOFF_MS}"),
        );
    }
    if node
        .retry_policy
        .max_backoff_ms
        .is_some_and(|max| max > MAX_RETRY_BACKOFF_MS)
    {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            format!("{base}.retryPolicy.maxBackoffMs"),
            format!("maxBackoffMs cannot exceed {MAX_RETRY_BACKOFF_MS}"),
        );
    }
    if node
        .retry_policy
        .max_backoff_ms
        .is_some_and(|max| max < node.retry_policy.initial_backoff_ms)
    {
        push(
            errors,
            GraphValidationCode::InvalidLimit,
            format!("{base}.retryPolicy.maxBackoffMs"),
            "maxBackoffMs cannot be smaller than initialBackoffMs",
        );
    }
    match node.effect_class {
        EffectClass::IdempotentWrite if node.idempotency_key.is_none() => {
            push(
                errors,
                GraphValidationCode::UnsafeRetry,
                format!("{base}.idempotencyKey"),
                "idempotent writes require a stable idempotency key binding",
            );
        }
        EffectClass::NonIdempotentWrite => {
            if node.retry_policy.max_attempts != 1 {
                push(
                    errors,
                    GraphValidationCode::UnsafeRetry,
                    format!("{base}.retryPolicy.maxAttempts"),
                    "non-idempotent writes must use exactly one attempt",
                );
            }
            if node.idempotency_key.is_some() {
                push(
                    errors,
                    GraphValidationCode::UnsafeRetry,
                    format!("{base}.idempotencyKey"),
                    "a node with an idempotency key must be classified idempotentWrite",
                );
            }
        }
        EffectClass::Pure | EffectClass::ReadOnly | EffectClass::IdempotentWrite => {}
    }
}

fn require_control_node_safety(
    node: &GraphNode,
    base: &str,
    kind: &str,
    errors: &mut Vec<GraphValidationError>,
) {
    if node.effect_class != EffectClass::Pure {
        push(
            errors,
            GraphValidationCode::InvalidNodeKind,
            format!("{base}.effectClass"),
            format!("{kind} nodes must be pure"),
        );
    }
    if node.retry_policy.max_attempts != 1 {
        push(
            errors,
            GraphValidationCode::UnsafeRetry,
            format!("{base}.retryPolicy.maxAttempts"),
            format!("{kind} nodes do not use retry attempts"),
        );
    }
    if node.timeout_ms.is_some() {
        push(
            errors,
            GraphValidationCode::InvalidNodeKind,
            format!("{base}.timeoutMs"),
            format!("{kind} nodes execute inside the scheduler and do not use dispatch timeouts"),
        );
    }
}

fn validate_edge_condition(
    edge: &super::model::GraphEdge,
    index: usize,
    nodes: &HashMap<String, &GraphNode>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    let base = format!("edges[{index}].when");
    match &edge.when {
        EdgeWhen::Always => {}
        EdgeWhen::Predicate { predicate } => {
            validate_predicate(
                predicate,
                base,
                nodes,
                Some(&edge.from_node_id),
                adjacency,
                errors,
            );
        }
        EdgeWhen::OnFailure { error_codes } => {
            let mut codes = HashSet::new();
            for (code_index, code) in error_codes.iter().enumerate() {
                let path = format!("{base}.errorCodes[{code_index}]");
                if code.trim().is_empty() {
                    push(
                        errors,
                        GraphValidationCode::Empty,
                        path,
                        "error code must not be empty",
                    );
                } else if !codes.insert(code) {
                    push(
                        errors,
                        GraphValidationCode::Duplicate,
                        path,
                        format!("duplicate error code '{code}'"),
                    );
                }
            }
        }
        EdgeWhen::OnApproval { .. } => {
            if !matches!(
                nodes.get(&edge.from_node_id).map(|node| &node.kind),
                Some(NodeKind::Approval { .. })
            ) {
                push(
                    errors,
                    GraphValidationCode::InvalidTopology,
                    base,
                    "onApproval edges must originate from an Approval node",
                );
            }
        }
    }
}

fn validate_predicate(
    predicate: &Predicate,
    path: String,
    nodes: &HashMap<String, &GraphNode>,
    consumer_node_id: Option<&str>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    match predicate {
        Predicate::Equals { left, right }
        | Predicate::NotEquals { left, right }
        | Predicate::GreaterThan { left, right }
        | Predicate::GreaterThanOrEqual { left, right }
        | Predicate::LessThan { left, right }
        | Predicate::LessThanOrEqual { left, right } => {
            validate_predicate_binding(
                left,
                format!("{path}.left"),
                nodes,
                consumer_node_id,
                adjacency,
                errors,
            );
            validate_predicate_binding(
                right,
                format!("{path}.right"),
                nodes,
                consumer_node_id,
                adjacency,
                errors,
            );
        }
        Predicate::Exists { value } | Predicate::Truthy { value } => {
            validate_predicate_binding(
                value,
                format!("{path}.value"),
                nodes,
                consumer_node_id,
                adjacency,
                errors,
            );
        }
        Predicate::And { predicates } | Predicate::Or { predicates } => {
            if predicates.is_empty() {
                push(
                    errors,
                    GraphValidationCode::Empty,
                    path.clone(),
                    "logical predicates must contain at least one child",
                );
            }
            for (index, child) in predicates.iter().enumerate() {
                validate_predicate(
                    child,
                    format!("{path}.predicates[{index}]"),
                    nodes,
                    consumer_node_id,
                    adjacency,
                    errors,
                );
            }
        }
        Predicate::Not { predicate } => {
            validate_predicate(
                predicate,
                format!("{path}.predicate"),
                nodes,
                consumer_node_id,
                adjacency,
                errors,
            );
        }
    }
}

fn validate_predicate_binding(
    binding: &ValueBinding,
    path: String,
    nodes: &HashMap<String, &GraphNode>,
    consumer_node_id: Option<&str>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    validate_binding_reference(binding, path.clone(), nodes, errors);
    if let (ValueBinding::NodeOutput { node_id, .. }, Some(consumer)) = (binding, consumer_node_id)
    {
        // Postconditions and outgoing-edge predicates run after the source
        // output has been recorded, so they may read that source as well as
        // any strict ancestor.
        if nodes.contains_key(node_id)
            && node_id != consumer
            && !path_exists(node_id, consumer, adjacency)
        {
            push(
                errors,
                GraphValidationCode::InvalidBinding,
                path,
                format!(
                    "predicate node output '{node_id}' must come from '{consumer}' or one of its \
                     upstream nodes"
                ),
            );
        }
    }
}

/// A `NodeOutput` binding is a data dependency, not merely a topological
/// reference. Ordinary nodes use OR-merge readiness, so reachability alone
/// does not prove that the producer succeeded before the consumer became
/// runnable. Require the producer to dominate the consumer and reject any
/// route from the producer's failure edge to that consumer.
fn validate_node_output_availability(
    definition: &GraphDefinition,
    nodes: &HashMap<String, &GraphNode>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    for (node_index, node) in definition.nodes.iter().enumerate() {
        let base = format!("nodes[{node_index}]");
        for (binding_index, binding) in node.input_bindings.iter().enumerate() {
            validate_available_output_binding(
                &binding.value,
                format!("{base}.inputBindings[{binding_index}].value"),
                &node.node_id,
                false,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
        if let Some(binding) = node.idempotency_key.as_ref() {
            validate_available_output_binding(
                binding,
                format!("{base}.idempotencyKey"),
                &node.node_id,
                false,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
        if let Some(predicate) = node.postcondition.as_ref() {
            validate_available_output_predicate(
                predicate,
                format!("{base}.postcondition"),
                &node.node_id,
                true,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
        match &node.kind {
            NodeKind::Guard { predicate } => validate_available_output_predicate(
                predicate,
                format!("{base}.predicate"),
                &node.node_id,
                false,
                definition,
                nodes,
                adjacency,
                errors,
            ),
            NodeKind::Expand { items, .. } => validate_available_output_binding(
                items,
                format!("{base}.items"),
                &node.node_id,
                false,
                definition,
                nodes,
                adjacency,
                errors,
            ),
            _ => {}
        }
    }
    for (edge_index, edge) in definition.edges.iter().enumerate() {
        if let EdgeWhen::Predicate { predicate } = &edge.when {
            validate_available_output_predicate(
                predicate,
                format!("edges[{edge_index}].when.predicate"),
                &edge.from_node_id,
                true,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_available_output_predicate(
    predicate: &Predicate,
    path: String,
    consumer: &str,
    allow_self: bool,
    definition: &GraphDefinition,
    nodes: &HashMap<String, &GraphNode>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    match predicate {
        Predicate::Equals { left, right }
        | Predicate::NotEquals { left, right }
        | Predicate::GreaterThan { left, right }
        | Predicate::GreaterThanOrEqual { left, right }
        | Predicate::LessThan { left, right }
        | Predicate::LessThanOrEqual { left, right } => {
            validate_available_output_binding(
                left,
                format!("{path}.left"),
                consumer,
                allow_self,
                definition,
                nodes,
                adjacency,
                errors,
            );
            validate_available_output_binding(
                right,
                format!("{path}.right"),
                consumer,
                allow_self,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
        Predicate::Exists { value } | Predicate::Truthy { value } => {
            validate_available_output_binding(
                value,
                format!("{path}.value"),
                consumer,
                allow_self,
                definition,
                nodes,
                adjacency,
                errors,
            );
        }
        Predicate::And { predicates } | Predicate::Or { predicates } => {
            for (index, child) in predicates.iter().enumerate() {
                validate_available_output_predicate(
                    child,
                    format!("{path}.predicates[{index}]"),
                    consumer,
                    allow_self,
                    definition,
                    nodes,
                    adjacency,
                    errors,
                );
            }
        }
        Predicate::Not { predicate } => validate_available_output_predicate(
            predicate,
            format!("{path}.predicate"),
            consumer,
            allow_self,
            definition,
            nodes,
            adjacency,
            errors,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_available_output_binding(
    binding: &ValueBinding,
    path: String,
    consumer: &str,
    allow_self: bool,
    definition: &GraphDefinition,
    nodes: &HashMap<String, &GraphNode>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    let ValueBinding::NodeOutput {
        node_id: producer, ..
    } = binding
    else {
        return;
    };
    if !nodes.contains_key(producer) || !nodes.contains_key(consumer) {
        return;
    }
    if producer == consumer {
        if !allow_self {
            push(
                errors,
                GraphValidationCode::InvalidBinding,
                path,
                format!(
                    "node output '{producer}' is not available while node '{consumer}' is \
                     executing"
                ),
            );
        }
        return;
    }

    if path_exists_avoiding(&definition.entry_node_id, consumer, producer, adjacency) {
        push(
            errors,
            GraphValidationCode::InvalidBinding,
            path.clone(),
            format!(
                "node output '{producer}' is not guaranteed before '{consumer}'; its producer \
                 must appear on every path from the entry node"
            ),
        );
    }
    let reachable_after_producer_failure = definition.edges.iter().any(|edge| {
        edge.from_node_id == *producer
            && matches!(edge.when, EdgeWhen::OnFailure { .. })
            && (edge.to_node_id == consumer || path_exists(&edge.to_node_id, consumer, adjacency))
    });
    if reachable_after_producer_failure {
        push(
            errors,
            GraphValidationCode::InvalidBinding,
            path,
            format!(
                "node output '{producer}' may be absent because '{consumer}' is reachable from \
                 the producer's failure edge"
            ),
        );
    }
}

fn path_exists_avoiding(
    from: &str,
    to: &str,
    excluded: &str,
    adjacency: &HashMap<String, Vec<String>>,
) -> bool {
    if from == excluded {
        return false;
    }
    let mut queue = VecDeque::from([from.to_string()]);
    let mut visited = HashSet::new();
    while let Some(node) = queue.pop_front() {
        if node == excluded || !visited.insert(node.clone()) {
            continue;
        }
        if node == to {
            return true;
        }
        if let Some(targets) = adjacency.get(&node) {
            queue.extend(
                targets
                    .iter()
                    .filter(|target| target.as_str() != excluded)
                    .cloned(),
            );
        }
    }
    false
}

fn validate_binding(
    binding: &ValueBinding,
    path: String,
    nodes: &HashMap<String, &GraphNode>,
    consumer_node_id: Option<&str>,
    adjacency: &HashMap<String, Vec<String>>,
    errors: &mut Vec<GraphValidationError>,
) {
    validate_binding_reference(binding, path.clone(), nodes, errors);
    if let (ValueBinding::NodeOutput { node_id, .. }, Some(consumer)) = (binding, consumer_node_id)
    {
        if nodes.contains_key(node_id)
            && (node_id == consumer || !path_exists(node_id, consumer, adjacency))
        {
            push(
                errors,
                GraphValidationCode::InvalidBinding,
                path,
                format!("node output '{node_id}' must come from an upstream node of '{consumer}'"),
            );
        }
    }
}

fn validate_binding_reference(
    binding: &ValueBinding,
    path: String,
    nodes: &HashMap<String, &GraphNode>,
    errors: &mut Vec<GraphValidationError>,
) {
    match binding {
        ValueBinding::Literal { .. } => {}
        ValueBinding::Input { pointer } => {
            validate_pointer(errors, format!("{path}.pointer"), pointer);
        }
        ValueBinding::State { pointer } => {
            validate_pointer(errors, format!("{path}.pointer"), pointer);
            if pointer.is_empty()
                || pointer == "/nodes"
                || pointer.starts_with("/nodes/")
                || pointer == "/_graph"
                || pointer.starts_with("/_graph/")
            {
                push(
                    errors,
                    GraphValidationCode::InvalidBinding,
                    format!("{path}.pointer"),
                    "state bindings cannot read reserved '/nodes' or '/_graph' scheduler data; \
                     use nodeOutput for declared upstream outputs",
                );
            }
        }
        ValueBinding::NodeOutput { node_id, pointer } => {
            require_nonempty(errors, format!("{path}.nodeId"), node_id, "source node id");
            if !node_id.trim().is_empty() && !nodes.contains_key(node_id) {
                push(
                    errors,
                    GraphValidationCode::MissingReference,
                    format!("{path}.nodeId"),
                    format!("source node '{node_id}' does not exist"),
                );
            }
            validate_pointer(errors, format!("{path}.pointer"), pointer);
        }
        ValueBinding::ExpansionItem { item_name, pointer } => {
            require_nonempty(
                errors,
                format!("{path}.itemName"),
                item_name,
                "expansion item name",
            );
            validate_pointer(errors, format!("{path}.pointer"), pointer);
        }
    }
}

fn validate_pointer(errors: &mut Vec<GraphValidationError>, path: String, pointer: &str) {
    if !is_valid_json_pointer(pointer) {
        push(
            errors,
            GraphValidationCode::InvalidPointer,
            path,
            format!("'{pointer}' is not valid RFC 6901 JSON Pointer syntax"),
        );
        return;
    }
    if pointer.len() > MAX_JSON_POINTER_BYTES {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            path.clone(),
            format!("JSON Pointer exceeds {MAX_JSON_POINTER_BYTES} bytes"),
        );
    }
    if !pointer.is_empty() && pointer[1..].split('/').count() > MAX_JSON_POINTER_SEGMENTS {
        push(
            errors,
            GraphValidationCode::LimitExceeded,
            path,
            format!("JSON Pointer exceeds {MAX_JSON_POINTER_SEGMENTS} segments"),
        );
    }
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

fn validate_derived_revision(
    revision: &PlanRevision,
    failed_node_id: &str,
    explanation: Option<&String>,
    errors: &mut Vec<GraphValidationError>,
) {
    require_nonempty(
        errors,
        "reason.failedNodeId",
        failed_node_id,
        "failed node id",
    );
    if explanation.is_some_and(|value| value.trim().is_empty()) {
        push(
            errors,
            GraphValidationCode::Empty,
            "reason.explanation",
            "replan explanation must not be empty",
        );
    }
    match revision.parent_revision {
        Some(parent) if parent > 0 && parent < revision.revision => {}
        _ => push(
            errors,
            GraphValidationCode::InvalidRevision,
            "parentRevision",
            "fallback and replan revisions require a positive earlier parent revision",
        ),
    }
}

fn contains_cycle(
    adjacency: &HashMap<String, Vec<String>>,
    incoming_count: &HashMap<String, usize>,
) -> bool {
    let mut indegree = incoming_count.clone();
    let mut queue = indegree
        .iter()
        .filter_map(|(node, degree)| (*degree == 0).then_some(node.clone()))
        .collect::<VecDeque<_>>();
    let mut visited = 0;
    while let Some(node) = queue.pop_front() {
        visited += 1;
        if let Some(targets) = adjacency.get(&node) {
            for target in targets {
                let degree = indegree.get_mut(target).expect("known target");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(target.clone());
                }
            }
        }
    }
    visited != adjacency.len()
}

fn reachable_from(start: &str, adjacency: &HashMap<String, Vec<String>>) -> HashSet<String> {
    let start = start.to_string();
    reachable_from_many(std::iter::once(&start), adjacency)
}

fn reachable_from_many<'a>(
    starts: impl IntoIterator<Item = &'a String>,
    adjacency: &HashMap<String, Vec<String>>,
) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    for start in starts {
        if seen.insert(start.clone()) {
            queue.push_back(start.clone());
        }
    }
    while let Some(node) = queue.pop_front() {
        if let Some(targets) = adjacency.get(&node) {
            for target in targets {
                if seen.insert(target.clone()) {
                    queue.push_back(target.clone());
                }
            }
        }
    }
    seen
}

fn path_exists(source: &str, target: &str, adjacency: &HashMap<String, Vec<String>>) -> bool {
    reachable_from(source, adjacency).contains(target)
}

fn validate_schema_version(
    actual: u32,
    path: &str,
    label: &str,
    errors: &mut Vec<GraphValidationError>,
) {
    if actual != GRAPH_SCHEMA_VERSION {
        push(
            errors,
            GraphValidationCode::InvalidRevision,
            path,
            format!(
                "{label} schema version {actual} is unsupported; expected {GRAPH_SCHEMA_VERSION}"
            ),
        );
    }
}

fn require_nonempty(
    errors: &mut Vec<GraphValidationError>,
    path: impl Into<String>,
    value: &str,
    label: &str,
) {
    if value.trim().is_empty() {
        push(
            errors,
            GraphValidationCode::Empty,
            path,
            format!("{label} must not be empty"),
        );
    }
}

fn push(
    errors: &mut Vec<GraphValidationError>,
    code: GraphValidationCode,
    path: impl Into<String>,
    message: impl Into<String>,
) {
    errors.push(GraphValidationError {
        code,
        path: path.into(),
        message: message.into(),
    });
}

fn finish(errors: Vec<GraphValidationError>) -> Result<(), GraphValidationErrors> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(GraphValidationErrors { errors })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::runtime::graph::model::{
        GraphEdge, GraphLimits, JoinMode, NodeInputBinding, RetryPolicy,
    };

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
            required_permissions: vec!["read".to_string()],
            postcondition: None,
        }
    }

    fn edge(id: &str, from: &str, to: &str) -> GraphEdge {
        GraphEdge {
            edge_id: id.to_string(),
            from_node_id: from.to_string(),
            to_node_id: to.to_string(),
            when: EdgeWhen::Always,
            priority: 0,
        }
    }

    fn linear_graph() -> GraphDefinition {
        GraphDefinition {
            schema_version: 1,
            graph_id: "linear".to_string(),
            entry_node_id: "start".to_string(),
            terminal_node_ids: vec!["finish".to_string()],
            nodes: vec![tool_node("start"), tool_node("finish")],
            edges: vec![edge("start-finish", "start", "finish")],
            limits: GraphLimits::default(),
        }
    }

    #[test]
    fn accepts_valid_linear_graph() {
        validate_graph(&linear_graph()).unwrap();
    }

    #[test]
    fn rejects_duplicate_unreachable_and_dangling_nodes() {
        let mut graph = linear_graph();
        graph.nodes.push(tool_node("start"));
        graph.nodes.push(tool_node("orphan"));
        graph.edges.push(edge("dangling", "missing", "finish"));

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::Duplicate));
        assert!(errors.contains_code(GraphValidationCode::MissingReference));
        assert!(errors.contains_code(GraphValidationCode::InvalidTopology));
    }

    #[test]
    fn rejects_cycles_and_terminal_outgoing_edges() {
        let mut graph = linear_graph();
        graph.edges.push(edge("finish-start", "finish", "start"));

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::Cycle));
        assert!(errors.contains_code(GraphValidationCode::InvalidTopology));
    }

    #[test]
    fn enforces_fanout_and_join_inputs() {
        let mut graph = linear_graph();
        graph.limits.max_fanout = 1;
        graph.nodes.push(GraphNode {
            node_id: "join".to_string(),
            kind: NodeKind::Join {
                mode: JoinMode::All,
            },
            effect_class: EffectClass::Pure,
            input_bindings: Vec::new(),
            output_pointer: None,
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            required_permissions: Vec::new(),
            postcondition: None,
        });
        graph.edges.clear();
        graph.edges.push(edge("start-finish", "start", "finish"));
        graph.edges.push(edge("start-join", "start", "join"));
        graph.edges.push(edge("join-finish", "join", "finish"));

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::LimitExceeded));
        assert!(errors.errors.iter().any(|error| error
            .message
            .contains("Join nodes require at least two incoming")));
    }

    #[test]
    fn graph_declared_limits_cannot_raise_runtime_ceilings() {
        let mutations: [fn(&mut GraphLimits); 4] = [
            |limits: &mut GraphLimits| limits.max_nodes = MAX_GRAPH_NODES + 1,
            |limits: &mut GraphLimits| limits.max_fanout = MAX_GRAPH_FANOUT + 1,
            |limits: &mut GraphLimits| limits.max_subgraph_depth = MAX_GRAPH_SUBGRAPH_DEPTH + 1,
            |limits: &mut GraphLimits| limits.max_replans = MAX_GRAPH_REPLANS + 1,
        ];
        for mutate in mutations {
            let mut graph = linear_graph();
            mutate(&mut graph.limits);
            let errors = validate_graph(&graph).unwrap_err();
            assert!(errors.contains_code(GraphValidationCode::LimitExceeded));
        }
    }

    #[test]
    fn validates_json_pointers_and_upstream_bindings() {
        let mut graph = linear_graph();
        graph.nodes[1].input_bindings.push(NodeInputBinding {
            target_pointer: "not/a/pointer".to_string(),
            value: ValueBinding::NodeOutput {
                node_id: "finish".to_string(),
                pointer: "/value~2bad".to_string(),
            },
        });

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidPointer));
        assert!(errors.contains_code(GraphValidationCode::InvalidBinding));
        assert!(is_valid_json_pointer(""));
        assert!(is_valid_json_pointer("/a~0b/~1"));
        assert!(!is_valid_json_pointer("a"));
        assert!(!is_valid_json_pointer("/a~2"));
    }

    #[test]
    fn rejects_node_output_that_does_not_dominate_or_can_arrive_on_failure() {
        let mut alternate = GraphDefinition {
            schema_version: 1,
            graph_id: "alternate-data-path".to_string(),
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
                    priority: 1,
                },
                edge("producer-consumer", "producer", "consumer"),
                edge("alternate-consumer", "alternate", "consumer"),
            ],
            limits: GraphLimits::default(),
        };
        alternate.nodes[3].input_bindings.push(NodeInputBinding {
            target_pointer: "/value".to_string(),
            value: ValueBinding::NodeOutput {
                node_id: "producer".to_string(),
                pointer: String::new(),
            },
        });
        let errors = validate_graph(&alternate).unwrap_err();
        assert!(errors.errors.iter().any(|error| error
            .message
            .contains("must appear on every path from the entry node")));

        let mut failure_path = GraphDefinition {
            schema_version: 1,
            graph_id: "failure-data-path".to_string(),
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
                    priority: 1,
                },
                edge("success-consumer", "success", "consumer"),
            ],
            limits: GraphLimits::default(),
        };
        failure_path.nodes[3]
            .input_bindings
            .clone_from(&alternate.nodes[3].input_bindings);
        let errors = validate_graph(&failure_path).unwrap_err();
        assert!(errors.errors.iter().any(|error| error
            .message
            .contains("reachable from the producer's failure edge")));
    }

    #[test]
    fn accepts_dominating_successful_node_output_dependency() {
        let mut graph = linear_graph();
        graph.nodes[1].input_bindings.push(NodeInputBinding {
            target_pointer: "/value".to_string(),
            value: ValueBinding::NodeOutput {
                node_id: "start".to_string(),
                pointer: String::new(),
            },
        });
        validate_graph(&graph).unwrap();
    }

    #[test]
    fn caps_node_input_binding_count() {
        let mut graph = linear_graph();
        graph.nodes[0].input_bindings = (0..=MAX_NODE_INPUT_BINDINGS)
            .map(|index| NodeInputBinding {
                target_pointer: format!("/value-{index}"),
                value: ValueBinding::Literal {
                    value: json!(index),
                },
            })
            .collect();
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors
            .errors
            .iter()
            .any(|error| error.path.ends_with(".inputBindings")
                && error.code == GraphValidationCode::LimitExceeded));
    }

    #[test]
    fn rejects_overlapping_inputs_and_reserved_output_state() {
        let mut graph = linear_graph();
        graph.nodes[0].input_bindings = vec![
            NodeInputBinding {
                target_pointer: "/items".to_string(),
                value: ValueBinding::Literal { value: json!([]) },
            },
            NodeInputBinding {
                target_pointer: "/items/1000000000".to_string(),
                value: ValueBinding::Literal {
                    value: json!("boom"),
                },
            },
        ];
        graph.nodes[0].output_pointer = Some("/_graph/edgeDecisions/fake".to_string());

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidBinding));
        assert!(errors.contains_code(GraphValidationCode::InvalidPointer));

        graph.nodes[0].input_bindings.clear();
        graph.nodes[0].output_pointer = Some("/nodes/finish".to_string());
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidPointer));

        graph.nodes[0].output_pointer = None;
        graph.nodes[0].input_bindings = vec![NodeInputBinding {
            target_pointer: "/hidden".to_string(),
            value: ValueBinding::State {
                pointer: "/nodes/finish".to_string(),
            },
        }];
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidBinding));
    }

    #[test]
    fn expansion_items_require_one_matching_direct_expand_source() {
        let mut graph = linear_graph();
        graph.nodes[1].input_bindings.push(NodeInputBinding {
            target_pointer: String::new(),
            value: ValueBinding::ExpansionItem {
                item_name: "item".to_string(),
                pointer: String::new(),
            },
        });
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidBinding));

        graph.nodes[0].kind = NodeKind::Expand {
            items: ValueBinding::Input {
                pointer: "/items".to_string(),
            },
            item_name: "item".to_string(),
            max_items: 16,
        };
        graph.nodes[0].effect_class = EffectClass::Pure;
        graph.nodes[0].required_permissions.clear();
        graph.nodes[0].output_pointer = None;
        validate_graph(&graph).unwrap();

        if let NodeKind::Expand { item_name, .. } = &mut graph.nodes[0].kind {
            *item_name = "other".to_string();
        }
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidBinding));
    }

    #[test]
    fn enforces_retry_and_effect_safety() {
        let mut graph = linear_graph();
        graph.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        graph.nodes[0].retry_policy.max_attempts = 2;
        graph.nodes[1].effect_class = EffectClass::IdempotentWrite;

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::UnsafeRetry));
        assert!(errors
            .errors
            .iter()
            .any(|error| error.path.ends_with("idempotencyKey")));

        let mut graph = linear_graph();
        graph.nodes[0].retry_policy.max_attempts = MAX_NODE_ATTEMPTS + 1;
        graph.nodes[0].retry_policy.initial_backoff_ms = MAX_RETRY_BACKOFF_MS + 1;
        graph.nodes[0].timeout_ms = Some(MAX_NODE_TIMEOUT_MS + 1);
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::LimitExceeded));
        assert!(errors
            .errors
            .iter()
            .any(|error| error.path.ends_with("maxAttempts")));
        assert!(errors
            .errors
            .iter()
            .any(|error| error.path.ends_with("initialBackoffMs")));
        assert!(errors
            .errors
            .iter()
            .any(|error| error.path.ends_with("timeoutMs")));
    }

    #[test]
    fn restricted_agents_cannot_hide_tools() {
        let mut graph = linear_graph();
        graph.nodes[0].kind = NodeKind::RestrictedAgent {
            prompt: "Plan".to_string(),
            allowed_tools: vec!["read".to_string()],
            output_schema: Some(json!({"type": "object"})),
        };

        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidNodeKind));
    }

    #[test]
    fn opaque_and_subgraph_nodes_cannot_underdeclare_nested_effects() {
        let mut graph = linear_graph();
        graph.nodes[0].kind = NodeKind::OpaqueLegacy {
            adapter: "agent".to_string(),
            config: json!({"kind": "agent", "prompt": "work"}),
        };
        graph.nodes[0].effect_class = EffectClass::Pure;
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidNodeKind));

        graph.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        validate_graph(&graph).unwrap();

        graph.nodes[0].kind = NodeKind::Subgraph {
            template_id: "child".to_string(),
            version: 1,
        };
        graph.nodes[0].effect_class = EffectClass::ReadOnly;
        let errors = validate_graph(&graph).unwrap_err();
        assert!(errors.contains_code(GraphValidationCode::InvalidNodeKind));

        graph.nodes[0].effect_class = EffectClass::NonIdempotentWrite;
        validate_graph(&graph).unwrap();
    }

    #[test]
    fn validates_subgraph_depth_and_plan_revision_lineage() {
        let graph = linear_graph();
        let depth_errors =
            validate_graph_at_subgraph_depth(&graph, graph.limits.max_subgraph_depth + 1)
                .unwrap_err();
        assert!(depth_errors.contains_code(GraphValidationCode::LimitExceeded));

        let revision = PlanRevision {
            context_refs: Vec::new(),
            constraint_revision: 0,
            schema_version: 1,
            run_id: "run".to_string(),
            revision: 2,
            parent_revision: None,
            reason: PlanRevisionReason::Replan {
                failed_node_id: "start".to_string(),
                explanation: "try a different input".to_string(),
            },
            graph,
            content_hash: "hash".to_string(),
            created_at_ts: 1,
        };
        let revision_errors = validate_plan_revision(&revision).unwrap_err();
        assert!(revision_errors.contains_code(GraphValidationCode::InvalidRevision));
    }
}
