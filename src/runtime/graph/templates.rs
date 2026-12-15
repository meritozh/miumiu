use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use super::frontier::graph_output;
use super::journal::{GraphStore, Stored};
use super::model::{
    GraphDefinition, GraphRunStatus, NodeKind, TemplateValidationReport, WorkflowTemplateVersion,
    GRAPH_SCHEMA_VERSION,
};
use super::validator::validate_template_version;

const BUILTIN_VALIDATOR: &str = "miumiu.graph-template-v1";
const REDACTED: &str = "[REDACTED]";

fn default_input_schema() -> Value {
    json!({ "type": "object", "properties": {} })
}
fn default_empty_schema() -> Value {
    json!({})
}
fn deserialize_schema_or<'de, D: Deserializer<'de>>(
    deserializer: D,
    fallback: fn() -> Value,
) -> Result<Value, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .filter(|v| !v.is_null())
        .unwrap_or_else(fallback))
}
fn deserialize_input_schema<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    deserialize_schema_or(d, default_input_schema)
}
fn deserialize_empty_schema<'de, D: Deserializer<'de>>(d: D) -> Result<Value, D::Error> {
    deserialize_schema_or(d, default_empty_schema)
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveTemplateRequest {
    pub template_id: String,
    pub origin_run_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub intent: String,
    #[serde(default = "default_input_schema", deserialize_with = "deserialize_input_schema")]
    pub input_schema: Value,
    #[serde(default = "default_empty_schema", deserialize_with = "deserialize_empty_schema")]
    pub state_schema: Value,
    #[serde(default = "default_empty_schema", deserialize_with = "deserialize_empty_schema")]
    pub output_schema: Value,
    #[serde(default)]
    pub tool_schema_hashes: BTreeMap<String, String>,
    #[serde(skip_deserializing)]
    pub now_ts: u64,
}

impl SaveTemplateRequest {
    pub fn new(
        template_id: impl Into<String>,
        origin_run_id: impl Into<String>,
        name: impl Into<String>,
        intent: impl Into<String>,
        now_ts: u64,
    ) -> Self {
        Self {
            template_id: template_id.into(),
            origin_run_id: origin_run_id.into(),
            name: name.into(),
            description: String::new(),
            intent: intent.into(),
            input_schema: json!({ "type": "object", "properties": {} }),
            state_schema: json!({}),
            output_schema: json!({}),
            tool_schema_hashes: BTreeMap::new(),
            now_ts,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateSelector {
    Latest,
    Version(u64),
}

pub fn save_template_from_run(
    store: &GraphStore,
    request: SaveTemplateRequest,
) -> Result<Stored<WorkflowTemplateVersion>> {
    require_nonempty("template_id", &request.template_id)?;
    require_nonempty("origin_run_id", &request.origin_run_id)?;
    require_nonempty("name", &request.name)?;
    require_nonempty("intent", &request.intent)?;

    let run = store
        .get_run(&request.origin_run_id)?
        .ok_or_else(|| anyhow::anyhow!("unknown source graph run: {}", request.origin_run_id))?;
    if run.value.status != GraphRunStatus::Completed {
        anyhow::bail!(
            "source graph run '{}' is {:?}, not completed",
            request.origin_run_id,
            run.value.status
        );
    }
    let plan = store
        .get_plan(&request.origin_run_id, run.value.active_plan_revision)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "source graph run '{}' has no active plan",
                request.origin_run_id
            )
        })?;

    let mut graph = plan.value.graph;
    redact_graph(&mut graph, Some(&run.value.inputs))?;
    let tool_schema_hashes = merge_and_pin_tool_hashes(&mut graph, request.tool_schema_hashes)?;

    let mut input_schema = request.input_schema;
    let mut state_schema = request.state_schema;
    let mut output_schema = request.output_schema;
    for schema in [&mut input_schema, &mut state_schema, &mut output_schema] {
        redact_json(
            schema,
            RedactOpts {
                in_schema: true,
                ..Default::default()
            },
        );
    }

    validate_schema_instance("template input", &input_schema, &run.value.inputs)?;
    let mut public_state = run.value.state.clone();
    if let Some(object) = public_state.as_object_mut() {
        object.remove("_graph");
    }
    validate_schema_instance("template state", &state_schema, &public_state)?;
    let output = graph_output(&graph, &run.value.state);
    validate_schema_instance("template output", &output_schema, &output)?;

    let versions = store
        .list_template_versions(&request.template_id)
        .context("list existing template versions")?;
    let version_number = versions.last().map_or(Ok(1_u64), |existing| {
        existing
            .value
            .version
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("template version overflow"))
    })?;

    let mut version = WorkflowTemplateVersion {
        origin_template: run.value.template.clone(),
        validation_reports: vec![TemplateValidationReport {
            validator: BUILTIN_VALIDATOR.to_string(),
            passed: true,
            diagnostics: Vec::new(),
            tested_run_ids: vec![request.origin_run_id.clone()],
            created_at_ts: request.now_ts,
        }],
        schema_version: GRAPH_SCHEMA_VERSION,
        template_id: request.template_id,
        version: version_number,
        name: request.name,
        description: request.description,
        intent: request.intent,
        input_schema,
        state_schema,
        output_schema,
        graph,
        tool_schema_hashes,
        origin_run_ids: vec![request.origin_run_id],
        content_hash: String::new(),
        created_at_ts: request.now_ts,
        published_at_ts: request.now_ts,
    };
    version.content_hash = template_content_hash(&version)?;
    validate_template_version(&version)
        .map_err(|error| anyhow::anyhow!("template version is invalid: {error}"))?;
    store.create_template_version(version)
}

pub fn resolve_template(
    store: &GraphStore,
    template_id: &str,
    selector: TemplateSelector,
) -> Result<Stored<WorkflowTemplateVersion>> {
    require_nonempty("template_id", template_id)?;
    let stored = match selector {
        TemplateSelector::Latest => store
            .list_template_versions(template_id)?
            .pop()
            .ok_or_else(|| anyhow::anyhow!("workflow template '{template_id}' does not exist"))?,
        TemplateSelector::Version(version) => {
            if version == 0 {
                anyhow::bail!("template version must be at least 1");
            }
            store
                .get_template_version(template_id, version)?
                .ok_or_else(|| {
                    anyhow::anyhow!("template version '{template_id}@{version}' is missing")
                })?
        }
    };
    validate_template_version(&stored.value)
        .map_err(|error| anyhow::anyhow!("template version is invalid: {error}"))?;
    if template_content_hash(&stored.value)? != stored.value.content_hash {
        anyhow::bail!(
            "template version '{}@{}' content hash mismatch",
            stored.value.template_id,
            stored.value.version
        );
    }
    Ok(stored)
}

pub fn template_content_hash(template: &WorkflowTemplateVersion) -> Result<String> {
    let canonical = json!({
        "name": template.name,
        "description": template.description,
        "intent": template.intent,
        "inputSchema": template.input_schema,
        "stateSchema": template.state_schema,
        "outputSchema": template.output_schema,
        "graph": template.graph,
        "toolSchemaHashes": template.tool_schema_hashes,
    });
    let encoded = serde_json::to_vec(&canonical).context("encode template content for hashing")?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

pub(crate) fn validate_schema_instance(label: &str, schema: &Value, instance: &Value) -> Result<()> {
    let validator = jsonschema::Validator::new(schema)
        .map_err(|error| anyhow::anyhow!("{label} schema is invalid: {error}"))?;
    validator
        .validate(instance)
        .map_err(|_| anyhow::anyhow!("{label} does not satisfy its JSON Schema"))
}

#[derive(Clone, Copy, Default)]
pub(crate) struct RedactOpts<'a> {
    pub in_schema: bool,
    pub public: Option<(fn(&str) -> String, fn(&str) -> String)>,
    pub sensitive_strings: Option<&'a BTreeSet<String>>,
    pub zero_typed: bool,
    pub sensitive_context: bool,
}

/// Unified secret redaction for public API payloads, schemas, diagnostics, and graphs.
pub(crate) fn redact_public_json(
    value: &mut Value,
    sanitize_error: fn(&str) -> String,
    redact_tokens: fn(&str) -> String,
) {
    redact_json(
        value,
        RedactOpts {
            public: Some((sanitize_error, redact_tokens)),
            ..Default::default()
        },
    );
}

pub(crate) fn redact_with_secrets(
    value: &mut Value,
    sensitive_strings: &BTreeSet<String>,
    zero_typed: bool,
) {
    redact_json(
        value,
        RedactOpts {
            sensitive_strings: Some(sensitive_strings),
            zero_typed,
            ..Default::default()
        },
    );
}

fn redact_json(value: &mut Value, opts: RedactOpts<'_>) {
    match value {
        Value::Object(object) if opts.in_schema => {
            if let Some(Value::Object(properties)) = object.get_mut("properties") {
                for (name, schema) in properties {
                    if is_secret_key(name) {
                        if let Value::Object(obj) = schema {
                            for key in ["default", "const", "enum", "example", "examples"] {
                                obj.remove(key);
                            }
                            obj.insert("writeOnly".to_string(), Value::Bool(true));
                        }
                    }
                    redact_json(schema, opts);
                }
            }
            for (key, child) in object {
                if key != "properties" {
                    let next_schema = !matches!(
                        key.as_str(),
                        "default" | "const" | "enum" | "example" | "examples"
                    );
                    redact_json(
                        child,
                        RedactOpts {
                            in_schema: next_schema,
                            ..opts
                        },
                    );
                }
            }
        }
        Value::Object(object) => {
            for (key, child) in object {
                if let Some((err_fn, _)) = opts.public {
                    if key.to_ascii_lowercase().ends_with("schema") {
                        redact_json(
                            child,
                            RedactOpts {
                                in_schema: true,
                                ..opts
                            },
                        );
                        continue;
                    }
                    if key == "toolSchemaHashes" {
                        continue;
                    }
                    if key.eq_ignore_ascii_case("error") {
                        if let Value::String(error) = child {
                            *error = err_fn(error);
                            continue;
                        }
                    }
                    if key.eq_ignore_ascii_case("diagnostics") {
                        if let Value::Array(items) = child {
                            for item in items {
                                if let Value::String(msg) = item {
                                    *msg = err_fn(msg);
                                }
                            }
                            continue;
                        }
                    }
                }
                if opts.sensitive_context || is_secret_key(key) {
                    if opts.zero_typed {
                        *child = match child {
                            Value::Null => Value::Null,
                            Value::Bool(_) => Value::Bool(false),
                            Value::Number(_) => Value::from(0),
                            Value::String(_) => Value::String(REDACTED.to_string()),
                            Value::Array(_) => Value::Array(Vec::new()),
                            Value::Object(_) => Value::Object(Map::new()),
                        };
                    } else {
                        *child = Value::String(REDACTED.to_string());
                    }
                } else {
                    redact_json(
                        child,
                        RedactOpts {
                            in_schema: false,
                            ..opts
                        },
                    );
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json(item, opts);
            }
        }
        Value::String(text) => {
            if let Some((_, tok_fn)) = opts.public {
                let redacted = tok_fn(text);
                if redacted.contains("<redacted>") {
                    *text = redacted;
                    return;
                }
            }
            if opts.sensitive_context
                || opts.sensitive_strings.is_some_and(|s| s.contains(text))
                || looks_like_credential(text)
            {
                *text = REDACTED.to_string();
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub(crate) fn collect_sensitive_strings(
    value: &Value,
    sensitive_context: bool,
    output: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                collect_sensitive_strings(child, sensitive_context || is_secret_key(key), output);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_sensitive_strings(item, sensitive_context, output);
            }
        }
        Value::String(text) if sensitive_context || looks_like_credential(text) => {
            output.insert(text.clone());
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn redact_graph(graph: &mut GraphDefinition, source_inputs: Option<&Value>) -> Result<()> {
    let mut sensitive_strings = BTreeSet::new();
    if let Some(source_inputs) = source_inputs {
        collect_sensitive_strings(source_inputs, false, &mut sensitive_strings);
    }
    let mut value = serde_json::to_value(&*graph).context("encode graph for secret redaction")?;
    redact_with_secrets(&mut value, &sensitive_strings, true);
    *graph = serde_json::from_value(value).context("decode redacted graph")?;
    Ok(())
}

fn merge_and_pin_tool_hashes(
    graph: &mut GraphDefinition,
    mut supplied: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    for node in &graph.nodes {
        if let NodeKind::Tool {
            tool_name,
            tool_schema_hash: Some(hash),
        } = &node.kind
        {
            if let Some(existing) = supplied.get(tool_name) {
                if existing != hash {
                    anyhow::bail!(
                        "tool schema hash for '{}' conflicts with node '{}'",
                        tool_name,
                        node.node_id
                    );
                }
            } else {
                supplied.insert(tool_name.clone(), hash.clone());
            }
        }
    }
    if !supplied.is_empty() {
        for node in &mut graph.nodes {
            if let NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } = &mut node.kind
            {
                if tool_schema_hash.is_none() {
                    let hash = supplied.get(tool_name).ok_or_else(|| {
                        anyhow::anyhow!(
                            "toolSchemaHashes: tool '{}' from node '{}' has no pinned contract hash",
                            tool_name,
                            node.node_id
                        )
                    })?;
                    require_nonempty("toolSchemaHash", hash)?;
                    *tool_schema_hash = Some(hash.clone());
                }
            }
        }
    }
    Ok(supplied)
}

pub(crate) fn is_secret_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "apikey"
            | "authorization"
            | "cookie"
            | "sessioncookie"
            | "privatekey"
            | "clientsecret"
            | "accesskey"
            | "secretkey"
            | "credential"
            | "credentials"
    ) || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("secret")
        || normalized.ends_with("token")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("clientsecret")
}

fn looks_like_credential(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("bearer ")
        || lower.contains("basic ")
        || lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xox")
        || trimmed.starts_with("AIza")
        || trimmed.contains("-----BEGIN PRIVATE KEY-----")
    {
        return true;
    }
    let jwt_like = trimmed.len() >= 32
        && trimmed.split('.').count() == 3
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    let entropy_like = trimmed.len() >= 32
        && !trimmed.chars().any(char::is_whitespace)
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '+' | '/' | '='))
        && trimmed.chars().any(|ch| ch.is_ascii_lowercase())
        && trimmed.chars().any(|ch| ch.is_ascii_uppercase())
        && trimmed.chars().any(|ch| ch.is_ascii_digit());
    jwt_like || entropy_like
}

fn require_nonempty(label: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "{label} must not be empty");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::graph::model::{
        EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRun, GraphRunStatus, NodeKind,
        PlanRevision, PlanRevisionReason, Predicate, RunEvent, RunEventKind, TemplateRef,
        ValueBinding,
    };
    use crate::runtime::store::RuntimeStore;
    use std::sync::Arc;

    fn store() -> (tempfile::TempDir, GraphStore) {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        (tmp, GraphStore::new(runtime))
    }

    fn seed_run(
        store: &GraphStore,
        run_id: &str,
        secret: &str,
        status: GraphRunStatus,
        origin_template: Option<TemplateRef>,
    ) {
        let graph = GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "research-graph".to_string(),
            entry_node_id: "step".to_string(),
            terminal_node_ids: vec!["step".to_string()],
            nodes: vec![GraphNode {
                node_id: "step".to_string(),
                kind: NodeKind::Guard {
                    predicate: Predicate::Truthy { value: ValueBinding::Literal { value: json!(secret) } },
                },
                effect_class: EffectClass::Pure,
                input_bindings: Vec::new(),
                output_pointer: Some("/result".to_string()),
                idempotency_key: None,
                retry_policy: Default::default(),
                timeout_ms: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        };
        let run = GraphRun {
            work_owner: None,
            context: Default::default(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            session_id: "session-1".to_string(),
            topic_id: None,
            profile_id: "default".to_string(),
            profile_revision: 1,
            feature_digest: miumiu_core::FeatureSnapshot::default().digest,
            tool_snapshot_digest: String::new(),
            parent_run_id: None,
            template: origin_template,
            active_plan_revision: 1,
            status,
            inputs: json!({ "apiKey": secret }),
            state: json!({ "nodes": { "step": { "status": "succeeded" } }, "result": { "ok": true } }),
            state_revision: 1,
            ready_node_ids: Vec::new(),
            running_node_id: None,
            next_event_seq: 1,
            replan_count: 0,
            suspension: None,
            started_at_ts: 1,
            updated_at_ts: 2,
            completed_at_ts: (status == GraphRunStatus::Completed).then_some(2),
            error: None,
        };
        let plan = PlanRevision {
            context_refs: Vec::new(),
            constraint_revision: 0,
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            revision: 1,
            parent_revision: None,
            reason: PlanRevisionReason::Initial,
            graph,
            content_hash: "h".to_string(),
            created_at_ts: 1,
        };
        let event = RunEvent {
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            sequence: 0,
            plan_revision: 1,
            state_revision: 0,
            kind: RunEventKind::RunCreated,
            node_execution_id: None,
            payload: json!({}),
            created_at_ts: 1,
        };
        store.create_run(run, plan, event).unwrap();
    }

    #[test]
    fn templates_redact_secrets_version_monotonically_and_verify_hashes() {
        let (_tmp, store) = store();
        seed_run(&store, "run-1", "sk-live-secret-9999", GraphRunStatus::Completed, None);
        let mut req1 = SaveTemplateRequest::new("research", "run-1", "Research", "search safely", 10);
        req1.input_schema = json!({
            "type": "object",
            "properties": { "apiKey": { "type": "string", "default": "sk-live-secret-9999" } },
            "required": ["apiKey"]
        });
        let v1 = save_template_from_run(&store, req1).unwrap();
        assert_eq!((v1.value.version, v1.value.origin_run_ids.as_slice(), &v1.value.origin_template), (1, &["run-1".to_string()][..], &None));
        let encoded = serde_json::to_string(&v1.value).unwrap();
        assert!(!encoded.contains("sk-live-secret-9999"));
        assert_eq!(v1.value.input_schema["properties"]["apiKey"]["writeOnly"], true);

        let origin = TemplateRef { template_id: "research".into(), version: 1 };
        seed_run(&store, "run-2", "plain", GraphRunStatus::Completed, Some(origin.clone()));
        let mut req2 = SaveTemplateRequest::new("research", "run-2", "Research v2", "improved", 20);
        req2.input_schema = json!({ "type": "object" });
        let v2 = save_template_from_run(&store, req2).unwrap();
        assert_eq!((v2.value.version, v2.value.origin_template.as_ref()), (2, Some(&origin)));
        assert_eq!(resolve_template(&store, "research", TemplateSelector::Latest).unwrap().value, v2.value);
        assert_eq!(resolve_template(&store, "research", TemplateSelector::Version(1)).unwrap().value, v1.value);

        seed_run(&store, "running", "x", GraphRunStatus::Running, None);
        assert!(save_template_from_run(&store, SaveTemplateRequest::new("t", "running", "T", "i", 1)).unwrap_err().to_string().contains("not completed"));
        assert!(resolve_template(&store, "missing", TemplateSelector::Latest).is_err());
        assert!(resolve_template(&store, "missing", TemplateSelector::Version(0)).is_err());

        let mut forged = v1.value;
        forged.template_id = "tampered-copy".into();
        forged.content_hash = "forged".into();
        store.create_template_version(forged).unwrap();
        assert!(resolve_template(&store, "tampered-copy", TemplateSelector::Version(1)).unwrap_err().to_string().contains("content hash mismatch"));
    }
}
