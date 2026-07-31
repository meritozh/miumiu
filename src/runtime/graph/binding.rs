use serde_json::{Map, Value};
use std::fmt;
use std::io::{self, Write};

use super::model::{GraphNode, NodeInputBinding, Predicate, ValueBinding};
use super::runtime_executor::MAX_NODE_INPUT_BYTES;

const MAX_JSON_ARRAY_INDEX: usize = 4_095;

pub(crate) struct BindingContext<'a> {
    pub inputs: &'a Value,
    pub state: &'a Value,
    pub expansion_item: Option<(&'a str, &'a Value)>,
}

#[derive(Debug)]
pub(crate) struct MaterializedNodeInputTooLarge {
    maximum: usize,
}

impl fmt::Display for MaterializedNodeInputTooLarge {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "materialized node input would exceed maximum of {} bytes",
            self.maximum
        )
    }
}

impl std::error::Error for MaterializedNodeInputTooLarge {}

pub(crate) fn build_node_input(
    node: &GraphNode,
    context: &BindingContext<'_>,
) -> anyhow::Result<Value> {
    let mut input = Value::Object(Map::new());
    for binding in &node.input_bindings {
        apply_input_binding_bounded(&mut input, binding, context, MAX_NODE_INPUT_BYTES)?;
    }
    Ok(input)
}

pub(crate) fn evaluate_predicate(
    predicate: &Predicate,
    context: &BindingContext<'_>,
) -> anyhow::Result<bool> {
    match predicate {
        Predicate::Equals { left, right } => {
            Ok(resolve_value(left, context)? == resolve_value(right, context)?)
        }
        Predicate::NotEquals { left, right } => {
            Ok(resolve_value(left, context)? != resolve_value(right, context)?)
        }
        Predicate::GreaterThan { left, right } => {
            compare_numbers(left, right, context, |a, b| a > b)
        }
        Predicate::GreaterThanOrEqual { left, right } => {
            compare_numbers(left, right, context, |a, b| a >= b)
        }
        Predicate::LessThan { left, right } => compare_numbers(left, right, context, |a, b| a < b),
        Predicate::LessThanOrEqual { left, right } => {
            compare_numbers(left, right, context, |a, b| a <= b)
        }
        Predicate::Exists { value } => Ok(!resolve_value(value, context)?.is_null()),
        Predicate::Truthy { value } => Ok(is_truthy(&resolve_value(value, context)?)),
        Predicate::And { predicates } => {
            for predicate in predicates {
                if !evaluate_predicate(predicate, context)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Predicate::Or { predicates } => {
            for predicate in predicates {
                if evaluate_predicate(predicate, context)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Predicate::Not { predicate } => Ok(!evaluate_predicate(predicate, context)?),
    }
}

pub(crate) fn resolve_value(
    binding: &ValueBinding,
    context: &BindingContext<'_>,
) -> anyhow::Result<Value> {
    Ok(resolve_value_ref(binding, context)?.clone())
}

pub(crate) fn record_node_output(
    state: &mut Value,
    node: &GraphNode,
    output: &Value,
) -> anyhow::Result<()> {
    let canonical_pointer = format!("/nodes/{}", escape_pointer_segment(&node.node_id));
    set_pointer(state, &canonical_pointer, output.clone())?;
    if let Some(pointer) = node.output_pointer.as_deref() {
        if pointer != canonical_pointer {
            set_pointer(state, pointer, output.clone())?;
        }
    }
    Ok(())
}

pub(crate) fn record_expanded_node_output(
    state: &mut Value,
    node: &GraphNode,
    index: usize,
    total: usize,
    output: &Value,
) -> anyhow::Result<()> {
    if index >= total {
        anyhow::bail!("expansion output index {index} exceeds total {total}");
    }
    let mut outputs = state
        .pointer(&format!("/nodes/{}", escape_pointer_segment(&node.node_id)))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_else(|| vec![Value::Null; total]);
    if outputs.len() != total {
        outputs.resize(total, Value::Null);
    }
    outputs[index] = output.clone();
    let value = Value::Array(outputs);
    let canonical_pointer = format!("/nodes/{}", escape_pointer_segment(&node.node_id));
    set_pointer(state, &canonical_pointer, value.clone())?;
    if let Some(pointer) = node.output_pointer.as_deref() {
        if pointer != canonical_pointer {
            set_pointer(state, pointer, value)?;
        }
    }
    Ok(())
}

pub(crate) fn stable_hash(value: &Value) -> anyhow::Result<String> {
    let encoded = serde_json::to_vec(value)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

pub(crate) fn stable_effect_key(run_id: &str, plan_revision: u32, node_id: &str) -> String {
    let material = format!("{run_id}\0{plan_revision}\0{node_id}");
    blake3::hash(material.as_bytes()).to_hex().to_string()
}

fn apply_input_binding_bounded(
    input: &mut Value,
    binding: &NodeInputBinding,
    context: &BindingContext<'_>,
    maximum_bytes: usize,
) -> anyhow::Result<()> {
    let value = resolve_value_ref(&binding.value, context)?;

    // Install a fixed-size placeholder first. This preserves the exact JSON
    // pointer/container/overwrite semantics while allowing the final encoded
    // size to be calculated without cloning the referenced value. The input
    // accumulated so far is already bounded, and the source is cloned only
    // after a streaming serializer proves the replacement will fit.
    set_pointer(input, &binding.target_pointer, Value::Null)?;
    let Some(placeholder_size) = serialized_size_bounded(input, maximum_bytes)? else {
        return Err(MaterializedNodeInputTooLarge {
            maximum: maximum_bytes,
        }
        .into());
    };
    const NULL_JSON_BYTES: usize = 4;
    let fixed_size = placeholder_size
        .checked_sub(NULL_JSON_BYTES)
        .ok_or_else(|| anyhow::anyhow!("materialized input placeholder size underflow"))?;
    let value_budget = maximum_bytes.saturating_sub(fixed_size);
    if serialized_size_bounded(value, value_budget)?.is_none() {
        return Err(MaterializedNodeInputTooLarge {
            maximum: maximum_bytes,
        }
        .into());
    }

    set_pointer(input, &binding.target_pointer, value.clone())
}

fn resolve_value_ref<'a>(
    binding: &'a ValueBinding,
    context: &'a BindingContext<'_>,
) -> anyhow::Result<&'a Value> {
    match binding {
        ValueBinding::Literal { value } => Ok(value),
        ValueBinding::Input { pointer } => resolve_pointer(context.inputs, pointer, "input"),
        ValueBinding::State { pointer } => resolve_pointer(context.state, pointer, "state"),
        ValueBinding::NodeOutput { node_id, pointer } => {
            let node_pointer = format!("/nodes/{}", escape_pointer_segment(node_id));
            let output = context.state.pointer(&node_pointer).ok_or_else(|| {
                anyhow::anyhow!("node output '{node_id}' is not available in graph state")
            })?;
            resolve_pointer(output, pointer, &format!("node output '{node_id}'"))
        }
        ValueBinding::ExpansionItem { item_name, pointer } => {
            let Some((active_name, item)) = context.expansion_item else {
                anyhow::bail!(
                    "expansion binding '{item_name}' was evaluated outside an expansion item"
                );
            };
            if item_name != active_name {
                anyhow::bail!(
                    "expansion binding requested '{item_name}', active item is '{active_name}'"
                );
            }
            resolve_pointer(item, pointer, &format!("expansion item '{item_name}'"))
        }
    }
}

fn serialized_size_bounded(value: &Value, maximum_bytes: usize) -> anyhow::Result<Option<usize>> {
    let mut writer = BoundedSizeWriter {
        written: 0,
        maximum: maximum_bytes,
        exceeded: false,
    };
    match serde_json::to_writer(&mut writer, value) {
        Ok(()) => Ok(Some(writer.written)),
        Err(_) if writer.exceeded => Ok(None),
        Err(error) => Err(error.into()),
    }
}

struct BoundedSizeWriter {
    written: usize,
    maximum: usize,
    exceeded: bool,
}

impl Write for BoundedSizeWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(total) = self.written.checked_add(bytes.len()) else {
            self.exceeded = true;
            return Err(io::Error::other("serialized value size overflow"));
        };
        if total > self.maximum {
            self.exceeded = true;
            return Err(io::Error::other("serialized value exceeds bounded size"));
        }
        self.written = total;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn resolve_pointer<'a>(root: &'a Value, pointer: &str, label: &str) -> anyhow::Result<&'a Value> {
    if pointer.is_empty() {
        return Ok(root);
    }
    root.pointer(pointer)
        .ok_or_else(|| anyhow::anyhow!("{label} JSON pointer '{pointer}' did not resolve"))
}

fn compare_numbers(
    left: &ValueBinding,
    right: &ValueBinding,
    context: &BindingContext<'_>,
    predicate: impl FnOnce(f64, f64) -> bool,
) -> anyhow::Result<bool> {
    let left = resolve_value(left, context)?;
    let right = resolve_value(right, context)?;
    let left = left
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("left predicate operand is not numeric"))?;
    let right = right
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("right predicate operand is not numeric"))?;
    Ok(predicate(left, right))
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn set_pointer(root: &mut Value, pointer: &str, value: Value) -> anyhow::Result<()> {
    if pointer.is_empty() {
        *root = value;
        return Ok(());
    }
    if !pointer.starts_with('/') {
        anyhow::bail!("JSON pointer '{pointer}' must be empty or start with '/'");
    }

    let segments = pointer[1..]
        .split('/')
        .map(unescape_pointer_segment)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let mut current = root;
    for (index, segment) in segments.iter().enumerate() {
        let is_last = index + 1 == segments.len();
        match current {
            Value::Object(map) => {
                if is_last {
                    map.insert(segment.clone(), value);
                    return Ok(());
                }
                current = map
                    .entry(segment.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
            }
            Value::Array(items) => {
                let item_index = segment.parse::<usize>().map_err(|_| {
                    anyhow::anyhow!(
                        "JSON pointer array segment '{segment}' is not a non-negative index"
                    )
                })?;
                if item_index > MAX_JSON_ARRAY_INDEX {
                    anyhow::bail!(
                        "JSON pointer array index {item_index} exceeds maximum \
                         {MAX_JSON_ARRAY_INDEX}"
                    );
                }
                while items.len() <= item_index {
                    items.push(Value::Null);
                }
                if is_last {
                    items[item_index] = value;
                    return Ok(());
                }
                if items[item_index].is_null() {
                    items[item_index] = Value::Object(Map::new());
                }
                current = &mut items[item_index];
            }
            Value::Null => {
                *current = Value::Object(Map::new());
                let Value::Object(map) = current else {
                    unreachable!()
                };
                if is_last {
                    map.insert(segment.clone(), value);
                    return Ok(());
                }
                current = map
                    .entry(segment.clone())
                    .or_insert_with(|| Value::Object(Map::new()));
            }
            _ => {
                anyhow::bail!("JSON pointer '{pointer}' traverses a scalar at segment '{segment}'")
            }
        }
    }
    Ok(())
}

fn escape_pointer_segment(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn unescape_pointer_segment(value: &str) -> anyhow::Result<String> {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '~' {
            output.push(ch);
            continue;
        }
        match chars.next() {
            Some('0') => output.push('~'),
            Some('1') => output.push('/'),
            Some(other) => anyhow::bail!("invalid JSON pointer escape '~{other}'"),
            None => anyhow::bail!("invalid trailing '~' in JSON pointer segment"),
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::graph::model::{EffectClass, NodeKind, RetryPolicy, ValueBinding};
    use serde_json::json;

    fn node(bindings: Vec<NodeInputBinding>) -> GraphNode {
        GraphNode {
            node_id: "child/one".into(),
            kind: NodeKind::Tool {
                tool_name: "echo".into(),
                tool_schema_hash: None,
            },
            effect_class: EffectClass::Pure,
            input_bindings: bindings,
            output_pointer: Some("/result".into()),
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: None,
            required_permissions: Vec::new(),
            postcondition: None,
        }
    }

    #[test]
    fn builds_nested_input_from_input_and_prior_output() {
        let state = json!({"nodes": {"prepare": {"value": 7}}});
        let context = BindingContext {
            inputs: &json!({"name": "miumiu"}),
            state: &state,
            expansion_item: None,
        };
        let input = build_node_input(
            &node(vec![
                NodeInputBinding {
                    target_pointer: "/request/name".into(),
                    value: ValueBinding::Input {
                        pointer: "/name".into(),
                    },
                },
                NodeInputBinding {
                    target_pointer: "/request/value".into(),
                    value: ValueBinding::NodeOutput {
                        node_id: "prepare".into(),
                        pointer: "/value".into(),
                    },
                },
            ]),
            &context,
        )
        .unwrap();
        assert_eq!(input, json!({"request": {"name": "miumiu", "value": 7}}));
    }

    #[test]
    fn records_canonical_and_declared_output_locations() {
        let mut state = json!({});
        record_node_output(&mut state, &node(Vec::new()), &json!({"ok": true})).unwrap();
        assert_eq!(
            state.pointer("/nodes/child~1one"),
            Some(&json!({"ok": true}))
        );
        assert_eq!(state.pointer("/result"), Some(&json!({"ok": true})));
    }

    #[test]
    fn refuses_unbounded_array_growth_from_ordered_bindings() {
        let context = BindingContext {
            inputs: &json!({}),
            state: &json!({}),
            expansion_item: None,
        };
        let error = build_node_input(
            &node(vec![
                NodeInputBinding {
                    target_pointer: "/items".into(),
                    value: ValueBinding::Literal { value: json!([]) },
                },
                NodeInputBinding {
                    target_pointer: "/items/1000000000".into(),
                    value: ValueBinding::Literal {
                        value: json!("boom"),
                    },
                },
            ]),
            &context,
        )
        .unwrap_err();
        assert!(error.to_string().contains("exceeds maximum"));
    }

    #[test]
    fn rejects_many_bindings_to_large_state_without_cloning_each_value() {
        let large = "x".repeat((16 * 1024 * 1024) - 1_024);
        let state = json!({"large": large});
        let context = BindingContext {
            inputs: &json!({}),
            state: &state,
            expansion_item: None,
        };
        let bindings = (0..64)
            .map(|index| NodeInputBinding {
                target_pointer: format!("/copies/{index}"),
                value: ValueBinding::State {
                    pointer: "/large".into(),
                },
            })
            .collect();

        let error = build_node_input(&node(bindings), &context).unwrap_err();

        assert!(error
            .downcast_ref::<MaterializedNodeInputTooLarge>()
            .is_some());
        assert!(error
            .to_string()
            .contains("materialized node input would exceed maximum"));
    }

    #[test]
    fn enforces_the_materialized_budget_cumulatively() {
        let state = json!({"chunk": "x".repeat(100 * 1024)});
        let context = BindingContext {
            inputs: &json!({}),
            state: &state,
            expansion_item: None,
        };
        let bindings = (0..3)
            .map(|index| NodeInputBinding {
                target_pointer: format!("/chunks/{index}"),
                value: ValueBinding::State {
                    pointer: "/chunk".into(),
                },
            })
            .collect();

        let error = build_node_input(&node(bindings), &context).unwrap_err();

        assert!(error
            .downcast_ref::<MaterializedNodeInputTooLarge>()
            .is_some());
    }

    #[test]
    fn bounded_materialization_preserves_overwrite_semantics() {
        let context = BindingContext {
            inputs: &json!({}),
            state: &json!({}),
            expansion_item: None,
        };
        let input = build_node_input(
            &node(vec![
                NodeInputBinding {
                    target_pointer: "/payload".into(),
                    value: ValueBinding::Literal {
                        value: Value::String("x".repeat(240 * 1024)),
                    },
                },
                NodeInputBinding {
                    target_pointer: "/payload".into(),
                    value: ValueBinding::Literal { value: json!("ok") },
                },
            ]),
            &context,
        )
        .unwrap();

        assert_eq!(input, json!({"payload": "ok"}));
    }

    #[test]
    fn predicates_resolve_typed_values() {
        let context = BindingContext {
            inputs: &json!({"count": 3}),
            state: &json!({}),
            expansion_item: None,
        };
        assert!(evaluate_predicate(
            &Predicate::GreaterThan {
                left: ValueBinding::Input {
                    pointer: "/count".into()
                },
                right: ValueBinding::Literal { value: json!(2) },
            },
            &context,
        )
        .unwrap());
    }
}
