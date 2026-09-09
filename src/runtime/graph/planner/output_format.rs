//! Wire examples generated from the executable graph types, so a planner need
//! not guess field names or enum tags from a Rust type name in its prompt.
use super::super::model::*;
use serde_json::{json, Value};

pub(super) fn examples() -> Value {
    let literal = ValueBinding::Literal { value: json!(true) };
    let other = ValueBinding::Literal {
        value: json!(false),
    };
    let predicate = Predicate::Truthy {
        value: literal.clone(),
    };
    let reasoning = NodeKind::RestrictedAgent {
        prompt: "Return a JSON object with a text field summarizing the supplied inputs.".into(),
        allowed_tools: Vec::new(),
        output_schema: Some(
            json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
        ),
    };
    let mut first = GraphNode {
        node_id: "example-analysis".into(),
        kind: reasoning.clone(),
        effect_class: EffectClass::Pure,
        input_bindings: vec![NodeInputBinding {
            target_pointer: "/topic".into(),
            value: ValueBinding::Literal {
                value: json!("example topic"),
            },
        }],
        output_pointer: None,
        idempotency_key: None,
        retry_policy: RetryPolicy::default(),
        timeout_ms: None,
        required_permissions: Vec::new(),
        postcondition: None,
    };
    let mut second = first.clone();
    second.node_id = "example-summary".into();
    second.input_bindings = vec![NodeInputBinding {
        target_pointer: "/prior".into(),
        value: ValueBinding::NodeOutput {
            node_id: first.node_id.clone(),
            pointer: "/text".into(),
        },
    }];
    let graph = GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: "example-graph".into(),
        entry_node_id: first.node_id.clone(),
        terminal_node_ids: vec![second.node_id.clone()],
        edges: vec![GraphEdge {
            edge_id: "example-edge".into(),
            from_node_id: first.node_id.clone(),
            to_node_id: second.node_id.clone(),
            when: EdgeWhen::Always,
            priority: 0,
        }],
        nodes: vec![first.clone(), second],
        limits: GraphLimits::default(),
    };
    first.output_pointer = Some("/result".into());
    first.idempotency_key = Some(ValueBinding::Input {
        pointer: "/immutableRequestId".into(),
    });
    first.timeout_ms = Some(60_000);
    first.postcondition = Some(predicate.clone());
    json!({
        "description":"Shape examples only. Choose your own task nodes, values and IDs. Limits must obey plannerCeiling. Tool names, hashes, effects and permissions must come from availableToolContracts. Keep all required graph, node and edge fields, even empty arrays. Optional node fields are illustrated separately; include only when needed.",
        "graph":graph,
        "nodeKinds":[
            NodeKind::Tool { tool_name:"<availableToolContracts.name>".into(),tool_schema_hash:Some("<matching schemaHash>".into()) },
            reasoning,
            NodeKind::Guard { predicate:predicate.clone() },
            NodeKind::Approval { prompt:"Ask the user for the required approval".into() },
            NodeKind::Expand { items:ValueBinding::Input { pointer:"/items".into() },item_name:"item".into(),max_items:16 },
            NodeKind::Join { mode:JoinMode::All },NodeKind::Join { mode:JoinMode::Any },
        ],
        "optionalNodeFields":{
            "outputPointer":first.output_pointer,"idempotencyKey":first.idempotency_key,"timeoutMs":first.timeout_ms,"postcondition":first.postcondition,
        },
        "valueBindings":[
            literal.clone(),ValueBinding::Input { pointer:"/field".into() },ValueBinding::State { pointer:"/field".into() },
            ValueBinding::NodeOutput { node_id:"producer-node".into(),pointer:"/field".into() },
            ValueBinding::ExpansionItem { item_name:"item".into(),pointer:"/field".into() },
        ],
        "edgeWhenVariants":[EdgeWhen::Always,EdgeWhen::Predicate { predicate:predicate.clone() },EdgeWhen::OnFailure { error_codes:vec!["error_code".into()] },EdgeWhen::OnApproval { approved:true }],
        "predicates":[
            Predicate::Equals { left:literal.clone(),right:other.clone() },Predicate::NotEquals { left:literal.clone(),right:other.clone() },
            Predicate::GreaterThan { left:literal.clone(),right:other.clone() },Predicate::GreaterThanOrEqual { left:literal.clone(),right:other.clone() },
            Predicate::LessThan { left:literal.clone(),right:other.clone() },Predicate::LessThanOrEqual { left:literal.clone(),right:other },
            Predicate::Exists { value:literal },predicate.clone(),Predicate::And { predicates:vec![predicate.clone()] },
            Predicate::Or { predicates:vec![predicate.clone()] },Predicate::Not { predicate:Box::new(predicate) },
        ],
    })
}
