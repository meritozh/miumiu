use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use super::frontier::graph_output;
use super::journal::{GraphStore, Stored};
use super::model::{
    GraphDefinition, GraphRunStatus, NodeKind, TemplateValidationReport, WorkflowTemplateVersion,
    GRAPH_SCHEMA_VERSION,
};
use super::validator::{validate_graph, validate_template_version};

const BUILTIN_VALIDATOR: &str = "miumiu.graph-template-v1";
const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, PartialEq)]
pub struct SaveTemplateRequest {
    pub template_id: String,
    pub origin_run_id: String,
    pub name: String,
    pub description: String,
    pub intent: String,
    pub input_schema: Value,
    pub state_schema: Value,
    pub output_schema: Value,
    pub tool_schema_hashes: BTreeMap<String, String>,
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

#[derive(Clone)]
pub struct TemplateManager {
    store: GraphStore,
}

impl TemplateManager {
    pub fn new(store: GraphStore) -> Self {
        Self { store }
    }

    /// Save an immutable template version directly from a durably completed graph run.
    pub fn save_from_run(
        &self,
        request: SaveTemplateRequest,
    ) -> Result<Stored<WorkflowTemplateVersion>> {
        require_nonempty("template_id", &request.template_id)?;
        require_nonempty("origin_run_id", &request.origin_run_id)?;
        require_nonempty("name", &request.name)?;
        require_nonempty("intent", &request.intent)?;

        let run = self
            .store
            .get_run(&request.origin_run_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown source graph run: {}", request.origin_run_id))?;
        if run.value.status != GraphRunStatus::Completed {
            anyhow::bail!(
                "source graph run '{}' is {:?}, not completed",
                request.origin_run_id,
                run.value.status
            );
        }
        let plan = self
            .store
            .get_plan(&request.origin_run_id, run.value.active_plan_revision)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "source graph run '{}' has no active plan",
                    request.origin_run_id
                )
            })?;

        let mut graph = plan.value.graph;
        redact_graph(&mut graph, Some(&run.value.inputs))?;
        let mut tool_schema_hashes = merge_tool_schema_hashes(&graph, request.tool_schema_hashes)?;
        if !tool_schema_hashes.is_empty() {
            pin_missing_tool_schema_hashes(&mut graph, &tool_schema_hashes)?;
        }
        validate_graph(&graph)
            .map_err(|error| anyhow::anyhow!("template graph is invalid: {error}"))?;

        let mut input_schema = request.input_schema;
        let mut state_schema = request.state_schema;
        let mut output_schema = request.output_schema;
        for schema in [&mut input_schema, &mut state_schema, &mut output_schema] {
            redact_schema_secrets(schema);
        }

        validate_schema_instance("template input", &input_schema, &run.value.inputs)?;
        let mut public_state = run.value.state.clone();
        if let Some(object) = public_state.as_object_mut() {
            object.remove("_graph");
        }
        validate_schema_instance("template state", &state_schema, &public_state)?;
        let output = graph_output(&graph, &run.value.state);
        validate_schema_instance("template output", &output_schema, &output)?;
        if !tool_schema_hashes.is_empty() {
            tool_schema_hashes = merge_tool_schema_hashes(&graph, tool_schema_hashes)?;
        }

        let versions = self
            .store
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
        self.store.create_template_version(version)
    }

    pub fn resolve(
        &self,
        template_id: &str,
        selector: TemplateSelector,
    ) -> Result<Stored<WorkflowTemplateVersion>> {
        require_nonempty("template_id", template_id)?;
        let stored = match selector {
            TemplateSelector::Latest => self
                .store
                .list_template_versions(template_id)?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("workflow template '{template_id}' does not exist"))?,
            TemplateSelector::Version(version) => {
                if version == 0 {
                    anyhow::bail!("template version must be at least 1");
                }
                self.store
                    .get_template_version(template_id, version)?
                    .ok_or_else(|| {
                        anyhow::anyhow!("template version '{template_id}@{version}' is missing")
                    })?
            }
        };
        verify_template_version(&stored.value)?;
        Ok(stored)
    }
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

pub(crate) fn redact_schema_secrets(schema: &mut Value) {
    sanitize_value(schema, true, false, None, None);
}

/// Unified secret redaction for public API payloads, schemas, and error diagnostics.
pub(crate) fn redact_public_json(
    value: &mut Value,
    sanitize_error: fn(&str) -> String,
    redact_tokens: fn(&str) -> String,
) {
    sanitize_value(value, false, true, Some(sanitize_error), Some(redact_tokens));
}

fn sanitize_value(
    value: &mut Value,
    in_schema: bool,
    sanitize_public_fields: bool,
    sanitize_error: Option<fn(&str) -> String>,
    redact_tokens: Option<fn(&str) -> String>,
) {
    match value {
        Value::Object(object) if in_schema => {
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
                    sanitize_value(schema, true, sanitize_public_fields, sanitize_error, redact_tokens);
                }
            }
            for (key, child) in object {
                if key != "properties" {
                    let next_schema = !matches!(
                        key.as_str(),
                        "default" | "const" | "enum" | "example" | "examples"
                    );
                    sanitize_value(
                        child,
                        next_schema,
                        sanitize_public_fields,
                        sanitize_error,
                        redact_tokens,
                    );
                }
            }
        }
        Value::Object(object) => {
            for (key, child) in object {
                if sanitize_public_fields {
                    if key.to_ascii_lowercase().ends_with("schema") {
                        sanitize_value(child, true, true, sanitize_error, redact_tokens);
                        continue;
                    }
                    if key == "toolSchemaHashes" {
                        continue;
                    }
                    if let (Some(err_fn), true) = (sanitize_error, key.eq_ignore_ascii_case("error")) {
                        if let Value::String(error) = child {
                            *error = err_fn(error);
                            continue;
                        }
                    }
                    if let (Some(err_fn), true) =
                        (sanitize_error, key.eq_ignore_ascii_case("diagnostics"))
                    {
                        if let Value::Array(items) = child {
                            for item in items {
                                if let Value::String(msg) = item {
                                    *msg = err_fn(msg);
                                }
                            }
                        }
                    }
                }
                if is_secret_key(key) {
                    *child = Value::String(REDACTED.to_string());
                } else {
                    sanitize_value(
                        child,
                        false,
                        sanitize_public_fields,
                        sanitize_error,
                        redact_tokens,
                    );
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_value(
                    item,
                    in_schema,
                    sanitize_public_fields,
                    sanitize_error,
                    redact_tokens,
                );
            }
        }
        Value::String(text) => {
            if let Some(tok_fn) = redact_tokens {
                let redacted = tok_fn(text);
                if redacted.contains("<redacted>") {
                    *text = redacted;
                    return;
                }
            }
            if looks_like_credential(text) {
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

pub(crate) fn redact_graph_value(
    value: &mut Value,
    sensitive_context: bool,
    sensitive_strings: &BTreeSet<String>,
) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if sensitive_context || is_secret_key(key) {
                    *child = match child {
                        Value::Null => Value::Null,
                        Value::Bool(_) => Value::Bool(false),
                        Value::Number(_) => Value::from(0),
                        Value::String(_) => Value::String(REDACTED.to_string()),
                        Value::Array(_) => Value::Array(Vec::new()),
                        Value::Object(_) => Value::Object(Map::new()),
                    };
                } else {
                    redact_graph_value(child, false, sensitive_strings);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_graph_value(item, sensitive_context, sensitive_strings);
            }
        }
        Value::String(text)
            if sensitive_context
                || sensitive_strings.contains(text)
                || looks_like_credential(text) =>
        {
            *text = REDACTED.to_string();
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
    redact_graph_value(&mut value, false, &sensitive_strings);
    *graph = serde_json::from_value(value).context("decode redacted graph")?;
    Ok(())
}

fn verify_template_version(template: &WorkflowTemplateVersion) -> Result<()> {
    validate_template_version(template)
        .map_err(|error| anyhow::anyhow!("template version is invalid: {error}"))?;
    let actual = template_content_hash(template)?;
    if actual != template.content_hash {
        anyhow::bail!(
            "template version '{}@{}' content hash mismatch",
            template.template_id,
            template.version
        );
    }
    Ok(())
}

fn merge_tool_schema_hashes(
    graph: &GraphDefinition,
    mut supplied: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    for node in &graph.nodes {
        let NodeKind::Tool {
            tool_name,
            tool_schema_hash: Some(hash),
        } = &node.kind
        else {
            continue;
        };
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
    Ok(supplied)
}

fn pin_missing_tool_schema_hashes(
    graph: &mut GraphDefinition,
    supplied: &BTreeMap<String, String>,
) -> Result<()> {
    for node in &mut graph.nodes {
        let NodeKind::Tool {
            tool_name,
            tool_schema_hash,
        } = &mut node.kind
        else {
            continue;
        };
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
    Ok(())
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
    use crate::runtime::graph::journal::GraphStore;
    use crate::runtime::graph::model::{
        EffectClass, GraphDefinition, GraphLimits, GraphNode, GraphRun, GraphRunStatus, NodeKind,
        PlanRevision, PlanRevisionReason, Predicate, RunEvent, RunEventKind, TemplateRef,
        ValueBinding,
    };
    use crate::runtime::store::RuntimeStore;
    use std::sync::Arc;

    fn setup() -> (tempfile::TempDir, GraphStore, TemplateManager) {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(tmp.path().join("store")).unwrap());
        let store = GraphStore::new(runtime);
        let manager = TemplateManager::new(store.clone());
        (tmp, store, manager)
    }

    fn seed_completed_run(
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
                    predicate: Predicate::Truthy {
                        value: ValueBinding::Literal {
                            value: json!(secret),
                        },
                    },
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
            thread_id: "thread-1".to_string(),
            profile_id: "default".to_string(),
            profile_revision: 1,
            feature_digest: miumiu_core::FeatureSnapshot::default().digest,
            tool_snapshot_digest: String::new(),
            parent_run_id: None,
            parent_execution_id: None,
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
    fn save_from_completed_run_redacts_secrets_and_creates_monotonic_immutable_versions() {
        let (_tmp, store, manager) = setup();
        seed_completed_run(
            &store,
            "run-1",
            "sk-live-secret-9999",
            GraphRunStatus::Completed,
            None,
        );
        let mut req1 = SaveTemplateRequest::new("research", "run-1", "Research", "search safely", 10);
        req1.input_schema = json!({
            "type": "object",
            "properties": { "apiKey": { "type": "string", "default": "sk-live-secret-9999" } },
            "required": ["apiKey"]
        });
        let v1 = manager.save_from_run(req1).unwrap();
        assert_eq!(v1.value.version, 1);
        assert_eq!(v1.value.origin_run_ids, vec!["run-1"]);
        assert_eq!(v1.value.origin_template, None);
        assert!(v1.value.validation_reports[0].passed);
        let encoded = serde_json::to_string(&v1.value).unwrap();
        assert!(!encoded.contains("sk-live-secret-9999"));
        assert_eq!(v1.value.input_schema["properties"]["apiKey"]["writeOnly"], true);

        let origin = TemplateRef {
            template_id: "research".into(),
            version: 1,
        };
        seed_completed_run(&store, "run-2", "plain", GraphRunStatus::Completed, Some(origin.clone()));
        let mut req2 = SaveTemplateRequest::new("research", "run-2", "Research v2", "improved", 20);
        req2.input_schema = json!({ "type": "object" });
        let v2 = manager.save_from_run(req2).unwrap();
        assert_eq!(v2.value.version, 2);
        assert_eq!(v2.value.origin_template, Some(origin));

        assert_eq!(
            manager.resolve("research", TemplateSelector::Latest).unwrap().value,
            v2.value
        );
        assert_eq!(
            manager.resolve("research", TemplateSelector::Version(1)).unwrap().value,
            v1.value
        );
    }

    #[test]
    fn rejects_incomplete_runs_missing_versions_and_tampered_hashes() {
        let (_tmp, store, manager) = setup();
        seed_completed_run(&store, "running", "x", GraphRunStatus::Running, None);
        let err = manager
            .save_from_run(SaveTemplateRequest::new("t", "running", "T", "i", 1))
            .unwrap_err();
        assert!(err.to_string().contains("not completed"));

        assert!(manager.resolve("missing", TemplateSelector::Latest).is_err());
        assert!(manager.resolve("missing", TemplateSelector::Version(0)).is_err());

        seed_completed_run(&store, "ok", "x", GraphRunStatus::Completed, None);
        let mut req = SaveTemplateRequest::new("tampered", "ok", "T", "i", 1);
        req.input_schema = json!({ "type": "object" });
        let mut v1 = manager.save_from_run(req).unwrap().value;
        v1.template_id = "tampered-copy".into();
        v1.content_hash = "forged".into();
        store.create_template_version(v1).unwrap();
        assert!(manager
            .resolve("tampered-copy", TemplateSelector::Version(1))
            .unwrap_err()
            .to_string()
            .contains("content hash mismatch"));
    }
}
