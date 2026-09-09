//! Model-facing context contract. A tagged request keeps operation parameters
//! correlated in strict tool APIs. Property maps use entries because those APIs
//! require closed object schemas; MMDB still receives its native typed maps.
use serde_json::{json, Map, Value};

fn object(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let properties: Map<String, Value> = fields.into_iter().map(|(k, v)| (k.into(), v)).collect();
    let required: Vec<_> = properties.keys().cloned().collect();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/$defs/{name}")})
}

fn array(items: Value) -> Value {
    json!({"type":"array","items":items})
}

fn nullable(value: Value) -> Value {
    json!({"anyOf":[value,{"type":"null"}]})
}

fn integer(minimum: u64, maximum: u64) -> Value {
    json!({"type":"integer","minimum":minimum,"maximum":maximum})
}

fn tagged(tag: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    object(std::iter::once(("kind", json!({"type":"string","enum":[tag]}))).chain(fields))
}

fn operation(command: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    object(std::iter::once(("command", json!({"type":"string","enum":[command]}))).chain(fields))
}

pub(in crate::runtime::context) fn context_ref_schema() -> Value {
    object([
        ("era", json!({"type":"string"})),
        ("owner", json!({"type":"string"})),
        (
            "kind",
            json!({"type":"string","enum":["type","object","relation","history","checkpoint","action","action_execution"]}),
        ),
        ("id", json!({"type":"string"})),
    ])
}

pub(in crate::runtime::context) fn record_pin_schema() -> Value {
    object([
        ("record", context_ref_schema()),
        ("revision", integer(1, u64::MAX)),
    ])
}

pub(super) fn input_schema() -> Value {
    let text = json!({"type":"string"});
    let timestamp = json!({"type":"integer"});
    let pin = reference("RecordPin");
    let context_ref = reference("ContextRef");
    let properties = array(object([
        ("name", text.clone()),
        ("value", reference("PropertyValue")),
    ]));
    let property_definitions = array(object([
        ("name", text.clone()),
        (
            "value",
            object([
                ("value_type", reference("PropertyType")),
                ("required", json!({"type":"boolean"})),
            ]),
        ),
    ]));
    let mut object_input = object([
        ("type_pin", pin.clone()),
        ("scope", reference("Scope")),
        ("properties", properties),
        ("sources", array(pin.clone())),
        (
            "information",
            json!({"type":"string","enum":["observation","inference","instruction"]}),
        ),
        ("temporal", reference("TemporalFacts")),
    ]);
    let mut relation_fields = object_input["properties"].as_object().unwrap().clone();
    relation_fields.insert("from".into(), context_ref.clone());
    relation_fields.insert("to".into(), context_ref.clone());
    let relation_required: Vec<_> = relation_fields.keys().cloned().collect();
    let relation_input = json!({"type":"object","properties":relation_fields,"required":relation_required,"additionalProperties":false});
    object_input["description"] = json!("A sourced object. Property names must match its type. Use inference for model-authored conclusions.");
    let cursor_fields = [
        (
            "query_digest",
            json!({"type":"array","items":integer(0,255),"minItems":32,"maxItems":32}),
        ),
        ("key", array(integer(0, 255))),
    ];
    let mut history_cursor_fields = cursor_fields.to_vec();
    history_cursor_fields.push(("offset", integer(0, u64::MAX)));
    let mut property_kinds: Vec<_> = ["text", "boolean", "integer", "number", "timestamp"]
        .into_iter()
        .map(|kind| tagged(kind, []))
        .collect();
    property_kinds.push(tagged(
        "reference",
        [("target_type", nullable(context_ref.clone()))],
    ));
    property_kinds.push(tagged("list", [("element", reference("PropertyType"))]));

    let definitions = json!({
        "ContextRef":context_ref_schema(),
        "RecordPin":object([("record",context_ref.clone()),("revision",integer(1,u64::MAX))]),
        "Scope":{"anyOf":[
            {"type":"string","enum":["Personal","System"]},
            object([("Workspace",text.clone())]), object([("Session",text.clone())]), object([("Artifact",text.clone())]),
        ]},
        "TemporalFacts":object([
            ("observed_at_ms",timestamp.clone()),("source_at_ms",nullable(timestamp.clone())),
            ("valid_from_ms",nullable(timestamp.clone())),("valid_to_ms",nullable(timestamp.clone())),
        ]),
        "PropertyType":{"anyOf":property_kinds},
        "PropertyValue":{"anyOf":[text.clone(),{"type":"boolean"},{"type":"number"},{"type":"null"},pin.clone(),array(reference("PropertyValue"))]},
        "TypeDefinition":object([
            ("name",text.clone()),("scope",reference("Scope")),
            ("kind",json!({"anyOf":[tagged("object",[]),tagged("relation",[("from_types",array(context_ref.clone())),("to_types",array(context_ref.clone()))])]})),
            ("properties",property_definitions.clone()),
        ]),
        "ObjectInput":object_input,
        "RelationInput":relation_input,
        "ActionDefinition":object([
            ("name",text.clone()),("description",text.clone()),("scope",reference("Scope")),
            ("target_type",pin.clone()),("inputs",property_definitions),
            ("preconditions",array(json!({"anyOf":[
                tagged("equals",[("property",text.clone()),("value",reference("PropertyValue"))]),
                tagged("exists",[("property",text.clone())]),
            ]}))),
            ("sources",array(pin.clone())),
        ]),
        "ContextQuery":object([
            ("text",text.clone()),("seeds",array(context_ref.clone())),("valid_at_ms",nullable(timestamp.clone())),
            ("budget",object([("max_candidates",integer(1,4096)),("max_edges",integer(0,4096)),("max_depth",integer(0,8)),("max_results",integer(1,100))])),
        ]),
        "RelationQuery":object([
            ("endpoint",context_ref.clone()),("direction",json!({"type":"string","enum":["incoming","outgoing","both"]})),
            ("type_filter",nullable(context_ref.clone())),("valid_at_ms",nullable(timestamp)),
            ("cursor",nullable(object(cursor_fields))), ("max_edges",integer(1,4096)),("limit",integer(1,100)),
        ]),
        "HistoryQuery":object([
            ("text",text.clone()),("session",nullable(text.clone())),("cursor",nullable(object(history_cursor_fields))),
            ("max_events",integer(1,4096)),("max_bytes",integer(1,16*1024*1024)),("limit",integer(1,100)),
        ]),
    });
    let operations = vec![
        operation(
            "define_action",
            [("definition", reference("ActionDefinition"))],
        ),
        operation(
            "revise_action",
            [
                ("expected", pin.clone()),
                ("definition", reference("ActionDefinition")),
            ],
        ),
        operation("find_action", [("name", text.clone())]),
        operation(
            "actions_for",
            [
                ("target", pin.clone()),
                ("limit", integer(1, 100)),
                ("after", nullable(context_ref.clone())),
            ],
        ),
        operation("define_type", [("definition", reference("TypeDefinition"))]),
        operation("find_type", [("name", text.clone())]),
        operation(
            "list_types",
            [("limit", integer(1, 100)), ("after", nullable(context_ref))],
        ),
        operation("save", [("input", reference("ObjectInput"))]),
        operation(
            "revise",
            [
                ("expected", pin.clone()),
                ("input", reference("ObjectInput")),
            ],
        ),
        operation("relate", [("input", reference("RelationInput"))]),
        operation(
            "revise_relation",
            [
                ("expected", pin.clone()),
                ("input", reference("RelationInput")),
            ],
        ),
        operation("relations", [("query", reference("RelationQuery"))]),
        operation("recall", [("query", reference("ContextQuery"))]),
        operation("search_history", [("query", reference("HistoryQuery"))]),
        operation(
            "history",
            [
                ("session", text.clone()),
                ("after", integer(0, u64::MAX)),
                ("limit", integer(1, 100)),
            ],
        ),
        operation("inspect", [("pin", pin.clone())]),
        operation(
            "read",
            [
                ("pin", pin.clone()),
                ("offset", integer(0, u64::MAX)),
                ("limit", integer(4, 65536)),
            ],
        ),
        operation(
            "save_note",
            [
                ("text", text.clone()),
                ("title", nullable(text)),
                ("sources", json!({"type":"array","items":pin,"minItems":1})),
            ],
        ),
    ];
    let mut schema = object([("request", json!({"anyOf":operations}))]);
    schema["$defs"] = definitions;
    schema
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    value: Value,
}

/// Only the model envelope uses entries. Direct native harness calls retain
/// the original MMDB-shaped command contract.
pub(super) fn normalize(input: &Value) -> anyhow::Result<Value> {
    let Some(request) = input.get("request") else {
        return Ok(input.clone());
    };
    static VALIDATOR: std::sync::OnceLock<jsonschema::Validator> = std::sync::OnceLock::new();
    let validator = VALIDATOR.get_or_init(|| {
        jsonschema::validator_for(&input_schema()).expect("context tool schema must be valid")
    });
    if let Err(error) = validator.validate(input) {
        anyhow::bail!(
            "invalid context request at {}: {error}",
            error.instance_path
        );
    }
    let mut request = request.clone();
    let map_path: &[&str] = match request["command"].as_str() {
        Some("define_type") => &["definition", "properties"],
        Some("define_action" | "revise_action") => &["definition", "inputs"],
        Some("save" | "revise" | "relate" | "revise_relation") => &["input", "properties"],
        _ => return Ok(request),
    };
    let value = &mut request[map_path[0]][map_path[1]];
    let entries: Vec<Entry> = serde_json::from_value(value.take())?;
    let mut map = Map::new();
    for entry in entries {
        anyhow::ensure!(
            !map.contains_key(&entry.name),
            "duplicate context property: {}",
            entry.name
        );
        map.insert(entry.name, entry.value);
    }
    *value = Value::Object(map);
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_operations_survive_strict_provider_conversion_and_reach_native_commands() {
        let record = json!({"era":"01M225C4A9MSCM96VQ3ZN38QN6","owner":"local-user","kind":"history","id":"01M225C64H2AD6P9Z5ZMD9YJ09"});
        let pin = json!({"record":record,"revision":1});
        let definition = json!({"name":"research.evidence","scope":"Personal","kind":{"kind":"object"},"properties":{"text":{"value_type":{"kind":"text"},"required":true}}});
        let input = json!({"type_pin":pin,"scope":"Personal","properties":{"text":"Finding"},"sources":[pin],"information":"inference","temporal":{"observed_at_ms":1,"source_at_ms":null,"valid_from_ms":null,"valid_to_ms":null}});
        let mut relation = input.clone();
        relation["from"] = record.clone();
        relation["to"] = record.clone();
        let action = json!({"name":"pmo.advance","description":"record progress","scope":"Personal","target_type":pin,"inputs":definition["properties"],"preconditions":[{"kind":"exists","property":"text"},{"kind":"equals","property":"text","value":"pending"}],"sources":[pin]});
        let native = vec![
            json!({"command":"define_action","definition":action}),
            json!({"command":"revise_action","expected":pin,"definition":action}),
            json!({"command":"find_action","name":"pmo.advance"}),
            json!({"command":"actions_for","target":pin,"limit":10,"after":null}),
            json!({"command":"define_type","definition":definition}),
            json!({"command":"find_type","name":"research.evidence"}),
            json!({"command":"list_types","limit":10,"after":null}),
            json!({"command":"save","input":input}),
            json!({"command":"revise","expected":pin,"input":input}),
            json!({"command":"relate","input":relation}),
            json!({"command":"revise_relation","expected":pin,"input":relation}),
            json!({"command":"relations","query":{"endpoint":record,"direction":"both","type_filter":null,"valid_at_ms":null,"cursor":null,"max_edges":100,"limit":10}}),
            json!({"command":"recall","query":{"text":"evidence","seeds":[record],"valid_at_ms":null,"budget":{"max_candidates":100,"max_edges":100,"max_depth":2,"max_results":10}}}),
            json!({"command":"search_history","query":{"text":"detail","session":null,"cursor":null,"max_events":100,"max_bytes":65536,"limit":10}}),
            json!({"command":"history","session":"research","after":0,"limit":10}),
            json!({"command":"inspect","pin":pin}),
            json!({"command":"read","pin":pin,"offset":0,"limit":65536}),
            json!({"command":"save_note","text":"finding","title":null,"sources":[pin]}),
        ];
        let schema = input_schema();
        let strict = rig_core::providers::openai::responses_api::ResponsesToolDefinition::function(
            "context",
            "",
            schema.clone(),
        );
        assert_eq!(
            strict.parameters, schema,
            "strict conversion must not erase or change argument semantics"
        );
        let validator = jsonschema::validator_for(&strict.parameters).unwrap();
        for expected in native {
            let mut wire = expected.clone();
            for (parent, field) in [
                ("definition", "properties"),
                ("definition", "inputs"),
                ("input", "properties"),
            ] {
                if let Some(map) = wire
                    .get(parent)
                    .and_then(|p| p.get(field))
                    .and_then(Value::as_object)
                {
                    wire[parent][field] = Value::Array(
                        map.iter()
                            .map(|(name, value)| json!({"name":name,"value":value}))
                            .collect(),
                    );
                }
            }
            let envelope = json!({"request":wire});
            assert!(validator.is_valid(&envelope), "{}", expected["command"]);
            let normalized = normalize(&envelope).unwrap();
            assert_eq!(normalized, expected);
            serde_json::from_value::<super::super::Command>(normalized).unwrap();
            assert_eq!(
                normalize(&expected).unwrap(),
                expected,
                "saved native commands remain readable"
            );
        }
    }

    #[test]
    fn duplicate_properties_and_extra_envelope_fields_are_rejected() {
        let entry = json!({"name":"text","value":{"value_type":{"kind":"text"},"required":true}});
        let mut input = json!({"request":{"command":"define_type","definition":{"name":"evidence","scope":"Personal","kind":{"kind":"object"},"properties":[entry,entry]}}});
        assert!(normalize(&input)
            .unwrap_err()
            .to_string()
            .contains("duplicate"));
        input["request"]["definition"]["properties"] = json!([entry]);
        assert!(normalize(&input).is_ok());
        input["owner"] = json!("someone-else");
        assert!(normalize(&input).is_err());
    }
}
