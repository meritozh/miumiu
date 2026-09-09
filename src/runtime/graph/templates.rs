use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use super::model::{
    CandidateTestRef, GraphDefinition, GraphRunStatus, NodeKind, TemplateAlias, TemplateCandidate,
    TemplateCandidateStatus, TemplateValidationReport, ValueBinding, WorkflowTemplateVersion,
    GRAPH_SCHEMA_VERSION,
};
use super::store::{CasWrite, GraphStore, Stored};
use super::validator::{
    is_valid_json_pointer, validate_template_candidate, validate_template_version, GraphValidator,
};

const BUILTIN_VALIDATOR: &str = "miumiu.graph-template-v1";
const REDACTED: &str = "[REDACTED]";

/// Converts one node input that was fixed during discovery into a reusable
/// workflow input.
///
/// `input_pointer` is resolved against the successful source run's `inputs`.
/// `target_pointer` identifies the node-local input binding to replace. The
/// existing binding must either be a literal equal to the source-run value or
/// already reference the same input pointer, which prevents a typo from
/// silently changing the graph's behavior.
#[derive(Debug, Clone, PartialEq)]
pub struct InputParameterization {
    pub node_id: String,
    pub target_pointer: String,
    pub input_pointer: String,
    pub schema: Option<Value>,
    pub required: bool,
}

impl InputParameterization {
    pub fn new(
        node_id: impl Into<String>,
        target_pointer: impl Into<String>,
        input_pointer: impl Into<String>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            target_pointer: target_pointer.into(),
            input_pointer: input_pointer.into(),
            schema: None,
            required: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DraftCandidateRequest {
    pub candidate_id: String,
    pub origin_run_id: String,
    pub intent: String,
    pub parameterizations: Vec<InputParameterization>,
    pub input_schema: Value,
    pub state_schema: Value,
    pub output_schema: Value,
    pub required_permissions: Vec<String>,
    pub tool_schema_hashes: BTreeMap<String, String>,
    pub now_ts: u64,
}

impl DraftCandidateRequest {
    pub fn new(
        candidate_id: impl Into<String>,
        origin_run_id: impl Into<String>,
        intent: impl Into<String>,
        now_ts: u64,
    ) -> Self {
        Self {
            candidate_id: candidate_id.into(),
            origin_run_id: origin_run_id.into(),
            intent: intent.into(),
            parameterizations: Vec::new(),
            input_schema: empty_object_schema(),
            state_schema: json!({}),
            output_schema: json!({}),
            required_permissions: Vec::new(),
            tool_schema_hashes: BTreeMap::new(),
            now_ts,
        }
    }
}

/// Mutable candidate fields. Identity, provenance creation time, and revision
/// are controlled by `TemplateManager`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CandidatePatch {
    pub proposed_graph: Option<GraphDefinition>,
    pub intent: Option<String>,
    pub input_schema: Option<Value>,
    pub state_schema: Option<Value>,
    pub output_schema: Option<Value>,
    pub required_permissions: Option<Vec<String>>,
    pub tool_schema_hashes: Option<BTreeMap<String, String>>,
    pub additional_origin_run_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromotionRequest {
    pub candidate_id: String,
    pub expected_candidate_revision: u64,
    pub template_id: String,
    pub name: String,
    pub description: String,
    pub now_ts: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromotionResult {
    pub version: Stored<WorkflowTemplateVersion>,
    pub candidate: Stored<TemplateCandidate>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedCandidateTestRun {
    pub graph: GraphDefinition,
    pub provenance: CandidateTestRef,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateSelector {
    Active,
    Version(u64),
}

/// Lifecycle service for reusable graph workflows.
///
/// Candidate graphs can be prepared only for explicit validation test runs;
/// they cannot be resolved through the production template namespace.
/// Promotion and alias activation remain separate manual operations.
#[derive(Clone)]
pub struct TemplateManager {
    store: GraphStore,
}

impl TemplateManager {
    pub fn new(store: GraphStore) -> Self {
        Self { store }
    }

    /// Resolve the exact current candidate graph for an explicitly labelled
    /// validation run. The caller still owns execution and records the
    /// resulting run ID as validation evidence.
    pub fn prepare_candidate_test_run(
        &self,
        candidate_id: &str,
        inputs: &Value,
    ) -> Result<PreparedCandidateTestRun> {
        require_nonempty("candidate_id", candidate_id)?;
        let stored = self
            .store
            .get_candidate(candidate_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown workflow candidate: {candidate_id}"))?;
        let candidate = stored.value;
        if candidate.revision != stored.revision {
            anyhow::bail!(
                "candidate '{candidate_id}' has inconsistent value and storage revisions"
            );
        }
        if candidate.status == TemplateCandidateStatus::Promoted {
            anyhow::bail!(
                "candidate '{candidate_id}' is already promoted; run its immutable template version"
            );
        }
        GraphValidator::validate(&candidate.proposed_graph)
            .map_err(|error| anyhow::anyhow!("candidate graph is invalid: {error}"))?;
        validate_schema_instance("candidate input", &candidate.input_schema, inputs)?;
        let content_hash = candidate_content_hash(&candidate)?;
        Ok(PreparedCandidateTestRun {
            graph: candidate.proposed_graph,
            provenance: CandidateTestRef {
                candidate_id: candidate.candidate_id,
                revision: stored.revision,
                content_hash,
            },
        })
    }

    /// Create a draft from the active plan of a durably completed graph run.
    pub fn create_draft_from_successful_run(
        &self,
        request: DraftCandidateRequest,
    ) -> Result<Stored<TemplateCandidate>> {
        require_nonempty("candidate_id", &request.candidate_id)?;
        require_nonempty("origin_run_id", &request.origin_run_id)?;
        require_nonempty("intent", &request.intent)?;

        let run = self.store.get_run(&request.origin_run_id)?.ok_or_else(|| {
            anyhow::anyhow!("unknown source graph run: {}", request.origin_run_id)
        })?;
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
                    "source graph run '{}' has no active plan revision {}",
                    request.origin_run_id,
                    run.value.active_plan_revision
                )
            })?;
        GraphValidator::validate(&plan.value.graph)
            .map_err(|error| anyhow::anyhow!("source graph is invalid: {error}"))?;

        let mut graph = plan.value.graph;
        // The template stays immutable; each invocation owns its plan revisions.
        let mut input_schema = request.input_schema;
        for parameter in &request.parameterizations {
            parameterize_node_input(&mut graph, &run.value.inputs, &mut input_schema, parameter)?;
        }

        pin_missing_tool_schema_hashes(&mut graph, &request.tool_schema_hashes)?;
        redact_graph(&mut graph, Some(&run.value.inputs))?;
        redact_schema_secrets(&mut input_schema);
        let mut state_schema = request.state_schema;
        redact_schema_secrets(&mut state_schema);
        let mut output_schema = request.output_schema;
        redact_schema_secrets(&mut output_schema);

        let required_permissions = merge_required_permissions(&graph, request.required_permissions);
        let tool_schema_hashes = merge_tool_schema_hashes(&graph, request.tool_schema_hashes)?;
        let candidate = TemplateCandidate {
            origin_template: run.value.template.clone(),
            schema_version: GRAPH_SCHEMA_VERSION,
            candidate_id: request.candidate_id,
            revision: 1,
            status: TemplateCandidateStatus::Draft,
            origin_run_ids: vec![request.origin_run_id],
            proposed_graph: graph,
            intent: request.intent,
            input_schema,
            state_schema,
            output_schema,
            required_permissions,
            tool_schema_hashes,
            validation_reports: Vec::new(),
            created_at_ts: request.now_ts,
            updated_at_ts: request.now_ts,
        };

        self.store.put_candidate(CasWrite::create(candidate))
    }

    /// CAS-update a mutable candidate. Every material edit returns it to Draft;
    /// older validation reports remain as audit history but cannot authorize a
    /// later promotion.
    pub fn update_candidate(
        &self,
        candidate_id: &str,
        expected_revision: u64,
        patch: CandidatePatch,
        now_ts: u64,
    ) -> Result<Stored<TemplateCandidate>> {
        let stored = self.candidate_for_update(candidate_id, expected_revision)?;
        if stored.value.status == TemplateCandidateStatus::Promoted {
            anyhow::bail!(
                "candidate '{}' was promoted and can no longer be edited",
                candidate_id
            );
        }

        let mut candidate = stored.value;
        if let Some(mut graph) = patch.proposed_graph {
            redact_graph(&mut graph, None)?;
            candidate.proposed_graph = graph;
        }
        if let Some(intent) = patch.intent {
            require_nonempty("intent", &intent)?;
            candidate.intent = intent;
        }
        if let Some(mut schema) = patch.input_schema {
            redact_schema_secrets(&mut schema);
            candidate.input_schema = schema;
        }
        if let Some(mut schema) = patch.state_schema {
            redact_schema_secrets(&mut schema);
            candidate.state_schema = schema;
        }
        if let Some(mut schema) = patch.output_schema {
            redact_schema_secrets(&mut schema);
            candidate.output_schema = schema;
        }
        if let Some(permissions) = patch.required_permissions {
            candidate.required_permissions = sorted_unique(permissions);
        }
        if let Some(tool_schema_hashes) = patch.tool_schema_hashes {
            candidate.tool_schema_hashes = tool_schema_hashes;
        }
        pin_missing_tool_schema_hashes(
            &mut candidate.proposed_graph,
            &candidate.tool_schema_hashes,
        )?;
        for run_id in patch.additional_origin_run_ids {
            require_completed_run(&self.store, &run_id)?;
            if !candidate.origin_run_ids.contains(&run_id) {
                candidate.origin_run_ids.push(run_id);
            }
        }
        candidate.origin_run_ids.sort();
        candidate.required_permissions =
            merge_required_permissions(&candidate.proposed_graph, candidate.required_permissions);
        candidate.tool_schema_hashes =
            merge_tool_schema_hashes(&candidate.proposed_graph, candidate.tool_schema_hashes)?;
        candidate.status = TemplateCandidateStatus::Draft;
        candidate.revision = next_revision(expected_revision, "candidate")?;
        candidate.updated_at_ts = now_ts;

        self.store
            .put_candidate(CasWrite::update(candidate, expected_revision))
    }

    /// Validate the current candidate revision and append a durable report.
    ///
    /// Validation failures are persisted as a Rejected candidate and returned
    /// normally so callers can inspect diagnostics without losing the report.
    pub fn validate_candidate(
        &self,
        candidate_id: &str,
        expected_revision: u64,
        tested_run_ids: Vec<String>,
        now_ts: u64,
    ) -> Result<Stored<TemplateCandidate>> {
        let stored = self.candidate_for_update(candidate_id, expected_revision)?;
        if stored.value.status == TemplateCandidateStatus::Promoted {
            anyhow::bail!(
                "candidate '{}' was already promoted and is immutable",
                candidate_id
            );
        }

        let mut candidate = stored.value;
        let mut diagnostics = candidate_diagnostics(&candidate);
        if tested_run_ids.is_empty() {
            diagnostics.push(
                "testedRunIds: at least one completed run of this candidate revision is required"
                    .to_string(),
            );
        }
        for run_id in &tested_run_ids {
            if let Err(error) = validate_candidate_run(&self.store, &candidate, run_id) {
                diagnostics.push(error.to_string());
            }
        }
        let passed = diagnostics.is_empty();
        candidate.revision = next_revision(expected_revision, "candidate")?;
        candidate.validation_reports.push(TemplateValidationReport {
            validator: format!("{BUILTIN_VALIDATOR}@candidate-r{}", candidate.revision),
            passed,
            diagnostics,
            tested_run_ids,
            created_at_ts: now_ts,
        });
        candidate.status = if passed {
            TemplateCandidateStatus::Validated
        } else {
            TemplateCandidateStatus::Rejected
        };
        candidate.updated_at_ts = now_ts;

        self.store
            .put_candidate(CasWrite::update(candidate, expected_revision))
    }

    /// Explicitly promote a validated candidate to the next immutable version.
    ///
    /// Promotion never changes the active alias. Publishing the immutable
    /// version and marking the candidate promoted are one atomic store update.
    /// Historical partial promotions remain reconcilable by origin candidate
    /// and content hash.
    pub fn promote_candidate(&self, request: PromotionRequest) -> Result<PromotionResult> {
        require_nonempty("candidate_id", &request.candidate_id)?;
        require_nonempty("template_id", &request.template_id)?;
        require_nonempty("name", &request.name)?;

        let stored = self
            .candidate_for_update(&request.candidate_id, request.expected_candidate_revision)
            .context("load candidate for promotion")?;
        let expected_hash =
            content_hash_for_candidate(&stored.value, &request.name, &request.description)?;

        let versions = self
            .store
            .list_template_versions(&request.template_id)
            .context("list existing template versions")?;
        if let Some(existing) = versions
            .iter()
            .find(|version| version.value.origin_candidate_id == request.candidate_id)
            .cloned()
        {
            if existing.value.content_hash != expected_hash {
                anyhow::bail!(
                    "candidate '{}' was already promoted with different content",
                    request.candidate_id
                );
            }
            verify_template_version(&existing.value)?;
            let promoted = self.mark_candidate_promoted(
                stored,
                request.expected_candidate_revision,
                request.now_ts,
            )?;
            return Ok(PromotionResult {
                version: existing,
                candidate: promoted,
            });
        }

        ensure_candidate_promotable(&stored.value)?;
        let version_number = versions.last().map_or(Ok(1_u64), |version| {
            version
                .value
                .version
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("template version overflow"))
        })?;
        let version = WorkflowTemplateVersion {
            origin_template: stored.value.origin_template.clone(),
            validation_reports: stored.value.validation_reports.clone(),
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: request.template_id,
            version: version_number,
            name: request.name,
            description: request.description,
            intent: stored.value.intent.clone(),
            input_schema: stored.value.input_schema.clone(),
            state_schema: stored.value.state_schema.clone(),
            output_schema: stored.value.output_schema.clone(),
            graph: stored.value.proposed_graph.clone(),
            required_permissions: stored.value.required_permissions.clone(),
            tool_schema_hashes: stored.value.tool_schema_hashes.clone(),
            origin_candidate_id: stored.value.candidate_id.clone(),
            origin_run_ids: stored.value.origin_run_ids.clone(),
            content_hash: expected_hash,
            created_at_ts: request.now_ts,
            published_at_ts: request.now_ts,
        };
        validate_template_version(&version)
            .map_err(|error| anyhow::anyhow!("template version is invalid: {error}"))?;

        let mut candidate = stored.value;
        candidate.status = TemplateCandidateStatus::Promoted;
        candidate.revision = next_revision(request.expected_candidate_revision, "candidate")?;
        candidate.updated_at_ts = request.now_ts;
        let (candidate, version) = self
            .store
            .promote_candidate(
                CasWrite::update(candidate, request.expected_candidate_revision),
                version,
            )
            .context("atomically promote candidate and create immutable template version")?;

        Ok(PromotionResult { version, candidate })
    }

    /// Create or CAS-update an active alias. Disabled versions cannot be made
    /// active without a separate future re-enable policy.
    pub fn set_active_alias(
        &self,
        template_id: &str,
        version: u64,
        expected_revision: u64,
        now_ts: u64,
    ) -> Result<Stored<TemplateAlias>> {
        require_nonempty("template_id", template_id)?;
        verify_resolvable_version(&self.store, template_id, version)?;
        let current = alias_for_update(&self.store, template_id, expected_revision)?;
        if current
            .as_ref()
            .is_some_and(|alias| alias.value.disabled_versions.contains(&version))
        {
            anyhow::bail!("template version '{template_id}@{version}' is disabled");
        }
        let alias = TemplateAlias {
            schema_version: GRAPH_SCHEMA_VERSION,
            template_id: template_id.to_string(),
            active_version: Some(version),
            disabled_versions: current
                .as_ref()
                .map_or_else(Vec::new, |stored| stored.value.disabled_versions.clone()),
            revision: next_revision(expected_revision, "template alias")?,
            updated_at_ts: now_ts,
        };
        write_alias(&self.store, alias, expected_revision)
    }

    /// Move an alias back to an earlier, still-enabled immutable version.
    pub fn rollback_alias(
        &self,
        template_id: &str,
        target_version: u64,
        expected_revision: u64,
        now_ts: u64,
    ) -> Result<Stored<TemplateAlias>> {
        let current = alias_for_update(&self.store, template_id, expected_revision)?
            .ok_or_else(|| anyhow::anyhow!("template alias '{}' does not exist", template_id))?;
        let active = current.value.active_version.ok_or_else(|| {
            anyhow::anyhow!("template alias '{}' has no active version", template_id)
        })?;
        if target_version >= active {
            anyhow::bail!(
                "rollback target {target_version} must be earlier than active version {active}"
            );
        }
        if current.value.disabled_versions.contains(&target_version) {
            anyhow::bail!("template version '{template_id}@{target_version}' is disabled");
        }
        verify_resolvable_version(&self.store, template_id, target_version)?;

        let mut alias = current.value;
        alias.active_version = Some(target_version);
        alias.revision = next_revision(expected_revision, "template alias")?;
        alias.updated_at_ts = now_ts;
        write_alias(&self.store, alias, expected_revision)
    }

    /// Disable the currently active immutable version and leave the alias with
    /// no executable target.
    pub fn disable_active_alias(
        &self,
        template_id: &str,
        expected_revision: u64,
        now_ts: u64,
    ) -> Result<Stored<TemplateAlias>> {
        let current = alias_for_update(&self.store, template_id, expected_revision)?
            .ok_or_else(|| anyhow::anyhow!("template alias '{}' does not exist", template_id))?;
        let active = current.value.active_version.ok_or_else(|| {
            anyhow::anyhow!("template alias '{}' has no active version", template_id)
        })?;

        let mut alias = current.value;
        alias.active_version = None;
        if !alias.disabled_versions.contains(&active) {
            alias.disabled_versions.push(active);
            alias.disabled_versions.sort_unstable();
        }
        alias.revision = next_revision(expected_revision, "template alias")?;
        alias.updated_at_ts = now_ts;
        write_alias(&self.store, alias, expected_revision)
    }

    /// Resolve only published immutable versions. Draft and validated
    /// candidates are intentionally outside this API.
    pub fn resolve(
        &self,
        template_id: &str,
        selector: TemplateSelector,
    ) -> Result<Stored<WorkflowTemplateVersion>> {
        require_nonempty("template_id", template_id)?;
        let alias = self.store.get_alias(template_id)?;
        let version = match selector {
            TemplateSelector::Active => alias
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("template alias '{}' does not exist", template_id))?
                .value
                .active_version
                .ok_or_else(|| {
                    anyhow::anyhow!("template alias '{}' has no active version", template_id)
                })?,
            TemplateSelector::Version(version) => version,
        };
        if version == 0 {
            anyhow::bail!("template version must be at least 1");
        }
        if alias
            .as_ref()
            .is_some_and(|alias| alias.value.disabled_versions.contains(&version))
        {
            anyhow::bail!("template version '{template_id}@{version}' is disabled");
        }

        let stored = self
            .store
            .get_template_version(template_id, version)?
            .ok_or_else(|| {
                anyhow::anyhow!("template version '{template_id}@{version}' is missing")
            })?;
        verify_template_version(&stored.value)?;
        Ok(stored)
    }

    fn candidate_for_update(
        &self,
        candidate_id: &str,
        expected_revision: u64,
    ) -> Result<Stored<TemplateCandidate>> {
        require_nonempty("candidate_id", candidate_id)?;
        if expected_revision == 0 {
            anyhow::bail!("candidate update requires a non-zero revision");
        }
        let stored = self
            .store
            .get_candidate(candidate_id)?
            .ok_or_else(|| anyhow::anyhow!("unknown template candidate: {candidate_id}"))?;
        if stored.revision != expected_revision {
            anyhow::bail!(
                "candidate revision conflict: expected {}, found {}",
                expected_revision,
                stored.revision
            );
        }
        Ok(stored)
    }

    fn mark_candidate_promoted(
        &self,
        stored: Stored<TemplateCandidate>,
        expected_revision: u64,
        now_ts: u64,
    ) -> Result<Stored<TemplateCandidate>> {
        if stored.value.status == TemplateCandidateStatus::Promoted {
            return Ok(stored);
        }
        let mut candidate = stored.value;
        candidate.status = TemplateCandidateStatus::Promoted;
        candidate.revision = next_revision(expected_revision, "candidate")?;
        candidate.updated_at_ts = now_ts;
        self.store
            .put_candidate(CasWrite::update(candidate, expected_revision))
    }
}

/// Recursively remove values under obvious credential-bearing keys.
pub fn redact_obvious_secrets(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if is_secret_key(key) {
                    *child = Value::String(REDACTED.to_string());
                } else {
                    redact_obvious_secrets(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_obvious_secrets(item);
            }
        }
        Value::String(text) if looks_like_credential(text) => {
            *text = REDACTED.to_string();
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Preserve JSON Schema structure (including a property named `apiKey` or
/// `password`) while removing examples/defaults that could contain the source
/// run's actual credential.
fn redact_schema_secrets(schema: &mut Value) {
    let Value::Object(object) = schema else {
        if let Value::Array(items) = schema {
            for item in items {
                redact_schema_secrets(item);
            }
        }
        return;
    };

    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        for (property_name, property_schema) in properties {
            if is_secret_key(property_name) {
                if let Value::Object(property_schema) = property_schema {
                    for key in ["default", "const", "enum", "example", "examples"] {
                        property_schema.remove(key);
                    }
                    property_schema.insert("writeOnly".to_string(), Value::Bool(true));
                }
            }
            redact_schema_secrets(property_schema);
        }
    }

    for (key, child) in object {
        if key == "properties" {
            continue;
        }
        if matches!(
            key.as_str(),
            "default" | "const" | "enum" | "example" | "examples"
        ) {
            redact_obvious_secrets(child);
        } else {
            redact_schema_secrets(child);
        }
    }
}

/// Stable hash of executable and descriptive template content. Identity,
/// version, timestamps, provenance, and the hash field itself are excluded so
/// the same reusable content has the same digest across publications.
pub fn template_content_hash(template: &WorkflowTemplateVersion) -> Result<String> {
    content_hash_for_fields(
        &template.name,
        &template.description,
        &template.intent,
        &template.input_schema,
        &template.state_schema,
        &template.output_schema,
        &template.graph,
        &template.required_permissions,
        &template.tool_schema_hashes,
    )
}

/// Stable digest of the mutable candidate content exercised by a validation
/// run. Candidate identity, revision, status, reports, provenance, and
/// timestamps are carried separately and intentionally excluded.
pub fn candidate_content_hash(candidate: &TemplateCandidate) -> Result<String> {
    let canonical = json!({
        "intent": candidate.intent,
        "inputSchema": candidate.input_schema,
        "stateSchema": candidate.state_schema,
        "outputSchema": candidate.output_schema,
        "graph": candidate.proposed_graph,
        "requiredPermissions": candidate.required_permissions,
        "toolSchemaHashes": candidate.tool_schema_hashes,
    });
    let encoded = serde_json::to_vec(&canonical).context("encode candidate content for hashing")?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

fn parameterize_node_input(
    graph: &mut GraphDefinition,
    run_inputs: &Value,
    input_schema: &mut Value,
    parameter: &InputParameterization,
) -> Result<()> {
    require_nonempty("parameter node_id", &parameter.node_id)?;
    if !is_valid_json_pointer(&parameter.target_pointer) {
        anyhow::bail!(
            "parameter target '{}' is not a valid JSON Pointer",
            parameter.target_pointer
        );
    }
    if parameter.input_pointer.is_empty() || !is_valid_json_pointer(&parameter.input_pointer) {
        anyhow::bail!(
            "parameter input '{}' must be a non-root JSON Pointer",
            parameter.input_pointer
        );
    }
    let source_value = run_inputs
        .pointer(&parameter.input_pointer)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "source run input '{}' does not exist",
                parameter.input_pointer
            )
        })?
        .clone();
    let node = graph
        .nodes
        .iter_mut()
        .find(|node| node.node_id == parameter.node_id)
        .ok_or_else(|| anyhow::anyhow!("unknown parameter target node '{}'", parameter.node_id))?;
    let binding = node
        .input_bindings
        .iter_mut()
        .find(|binding| binding.target_pointer == parameter.target_pointer)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "node '{}' has no input binding at '{}'",
                parameter.node_id,
                parameter.target_pointer
            )
        })?;

    match &binding.value {
        ValueBinding::Literal { value } if value == &source_value => {}
        ValueBinding::Input { pointer } if pointer == &parameter.input_pointer => {}
        ValueBinding::Literal { .. } => {
            anyhow::bail!(
                "node '{}' literal at '{}' does not equal source run input '{}'",
                parameter.node_id,
                parameter.target_pointer,
                parameter.input_pointer
            );
        }
        _ => {
            anyhow::bail!(
                "node '{}' binding at '{}' is not a reusable literal/input binding",
                parameter.node_id,
                parameter.target_pointer
            );
        }
    }
    binding.value = ValueBinding::Input {
        pointer: parameter.input_pointer.clone(),
    };

    let schema = parameter
        .schema
        .clone()
        .unwrap_or_else(|| schema_for_value(&source_value));
    jsonschema::Validator::new(&schema).map_err(|error| {
        anyhow::anyhow!(
            "schema for input '{}' is invalid: {error}",
            parameter.input_pointer
        )
    })?;
    insert_input_schema(
        input_schema,
        &parameter.input_pointer,
        schema,
        parameter.required,
    )
}

fn insert_input_schema(
    root: &mut Value,
    pointer: &str,
    leaf_schema: Value,
    required: bool,
) -> Result<()> {
    let tokens = decode_pointer(pointer)?;
    if tokens.is_empty() {
        anyhow::bail!("input parameter pointer must not address the document root");
    }
    ensure_object_schema(root, "input schema")?;

    let mut current = root;
    for (index, token) in tokens.iter().enumerate() {
        let is_leaf = index + 1 == tokens.len();
        let object = current
            .as_object_mut()
            .expect("ensure_object_schema guarantees object");
        if required {
            add_required_property(object, token)?;
        }
        let properties = object
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("input schema 'properties' must be an object"))?;
        if is_leaf {
            properties.insert(token.clone(), leaf_schema);
            return Ok(());
        }
        current = properties
            .entry(token.clone())
            .or_insert_with(empty_object_schema);
        ensure_object_schema(current, "nested input schema")?;
    }
    Ok(())
}

fn ensure_object_schema(value: &mut Value, label: &str) -> Result<()> {
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{label} must be a JSON object"))?;
    match object.get("type") {
        None => {
            object.insert("type".to_string(), Value::String("object".to_string()));
        }
        Some(Value::String(kind)) if kind == "object" => {}
        Some(_) => anyhow::bail!("{label} must have type 'object'"),
    }
    match object.get("properties") {
        None => {
            object.insert("properties".to_string(), Value::Object(Map::new()));
        }
        Some(Value::Object(_)) => {}
        Some(_) => anyhow::bail!("{label} 'properties' must be an object"),
    }
    Ok(())
}

fn add_required_property(object: &mut Map<String, Value>, property: &str) -> Result<()> {
    let required = object
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("input schema 'required' must be an array"))?;
    if !required
        .iter()
        .any(|entry| entry.as_str() == Some(property))
    {
        required.push(Value::String(property.to_string()));
    }
    Ok(())
}

fn decode_pointer(pointer: &str) -> Result<Vec<String>> {
    if !is_valid_json_pointer(pointer) {
        anyhow::bail!("invalid JSON Pointer: {pointer}");
    }
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    pointer[1..]
        .split('/')
        .map(|token| {
            let mut decoded = String::with_capacity(token.len());
            let mut chars = token.chars();
            while let Some(ch) = chars.next() {
                if ch == '~' {
                    match chars.next() {
                        Some('0') => decoded.push('~'),
                        Some('1') => decoded.push('/'),
                        _ => anyhow::bail!("invalid JSON Pointer escape in '{pointer}'"),
                    }
                } else {
                    decoded.push(ch);
                }
            }
            Ok(decoded)
        })
        .collect()
}

fn schema_for_value(value: &Value) -> Value {
    match value {
        Value::Null => json!({ "type": "null" }),
        Value::Bool(_) => json!({ "type": "boolean" }),
        Value::Number(number) if number.is_i64() || number.is_u64() => {
            json!({ "type": "integer" })
        }
        Value::Number(_) => json!({ "type": "number" }),
        Value::String(_) => json!({ "type": "string" }),
        Value::Array(_) => json!({ "type": "array" }),
        Value::Object(_) => json!({ "type": "object" }),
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

fn collect_sensitive_strings(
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

fn redact_graph_value(
    value: &mut Value,
    sensitive_context: bool,
    sensitive_strings: &BTreeSet<String>,
) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                let sensitive = sensitive_context || is_secret_key(key);
                if sensitive {
                    redact_typed_value(child);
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

fn redact_typed_value(value: &mut Value) {
    *value = match value {
        Value::Null => Value::Null,
        Value::Bool(_) => Value::Bool(false),
        Value::Number(_) => Value::from(0),
        Value::String(_) => Value::String(REDACTED.to_string()),
        Value::Array(_) => Value::Array(Vec::new()),
        Value::Object(_) => Value::Object(Map::new()),
    };
}

fn candidate_diagnostics(candidate: &TemplateCandidate) -> Vec<String> {
    let mut diagnostics = Vec::new();
    if let Err(errors) = validate_template_candidate(candidate) {
        diagnostics.extend(
            errors
                .errors
                .into_iter()
                .map(|error| format!("{}: {}", error.path, error.message)),
        );
    }
    validate_schema("inputSchema", &candidate.input_schema, &mut diagnostics);
    validate_schema("stateSchema", &candidate.state_schema, &mut diagnostics);
    validate_schema("outputSchema", &candidate.output_schema, &mut diagnostics);
    if graph_contains_redacted_value(&candidate.proposed_graph) {
        diagnostics.push(
            "proposedGraph: unresolved redacted credentials must be replaced with workflow input \
             bindings before validation"
                .to_string(),
        );
    }
    for permission in derive_required_permissions(&candidate.proposed_graph) {
        if !candidate.required_permissions.contains(&permission) {
            diagnostics.push(format!(
                "requiredPermissions: missing node permission '{permission}'"
            ));
        }
    }
    if let Err(error) =
        verify_tool_schema_hashes(&candidate.proposed_graph, &candidate.tool_schema_hashes)
    {
        diagnostics.push(error.to_string());
    }
    diagnostics
}

fn graph_contains_redacted_value(graph: &GraphDefinition) -> bool {
    serde_json::to_value(graph)
        .ok()
        .is_some_and(|value| contains_string(&value, REDACTED))
}

fn contains_string(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(value) => value == needle,
        Value::Array(items) => items.iter().any(|item| contains_string(item, needle)),
        Value::Object(object) => object.values().any(|child| contains_string(child, needle)),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

fn validate_schema(label: &str, schema: &Value, diagnostics: &mut Vec<String>) {
    if let Err(error) = jsonschema::Validator::new(schema) {
        diagnostics.push(format!("{label}: invalid JSON Schema: {error}"));
    }
}

fn ensure_candidate_promotable(candidate: &TemplateCandidate) -> Result<()> {
    if candidate.status != TemplateCandidateStatus::Validated {
        anyhow::bail!(
            "candidate '{}' must be validated before promotion; current status is {:?}",
            candidate.candidate_id,
            candidate.status
        );
    }
    if !candidate
        .validation_reports
        .last()
        .is_some_and(|report| report.passed)
    {
        anyhow::bail!(
            "candidate '{}' has no passing validation report for its current revision",
            candidate.candidate_id
        );
    }
    let diagnostics = candidate_diagnostics(candidate);
    if !diagnostics.is_empty() {
        anyhow::bail!(
            "candidate '{}' no longer passes validation: {}",
            candidate.candidate_id,
            diagnostics.join("; ")
        );
    }
    Ok(())
}

fn content_hash_for_candidate(
    candidate: &TemplateCandidate,
    name: &str,
    description: &str,
) -> Result<String> {
    content_hash_for_fields(
        name,
        description,
        &candidate.intent,
        &candidate.input_schema,
        &candidate.state_schema,
        &candidate.output_schema,
        &candidate.proposed_graph,
        &candidate.required_permissions,
        &candidate.tool_schema_hashes,
    )
}

#[allow(clippy::too_many_arguments)]
fn content_hash_for_fields(
    name: &str,
    description: &str,
    intent: &str,
    input_schema: &Value,
    state_schema: &Value,
    output_schema: &Value,
    graph: &GraphDefinition,
    required_permissions: &[String],
    tool_schema_hashes: &BTreeMap<String, String>,
) -> Result<String> {
    let canonical = json!({
        "name": name,
        "description": description,
        "intent": intent,
        "inputSchema": input_schema,
        "stateSchema": state_schema,
        "outputSchema": output_schema,
        "graph": graph,
        "requiredPermissions": required_permissions,
        "toolSchemaHashes": tool_schema_hashes,
    });
    let encoded = serde_json::to_vec(&canonical).context("encode template content for hashing")?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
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

fn verify_resolvable_version(store: &GraphStore, template_id: &str, version: u64) -> Result<()> {
    if version == 0 {
        anyhow::bail!("template version must be at least 1");
    }
    let template = store
        .get_template_version(template_id, version)?
        .ok_or_else(|| anyhow::anyhow!("template version '{template_id}@{version}' is missing"))?;
    verify_template_version(&template.value)
}

fn alias_for_update(
    store: &GraphStore,
    template_id: &str,
    expected_revision: u64,
) -> Result<Option<Stored<TemplateAlias>>> {
    let current = store.get_alias(template_id)?;
    match (&current, expected_revision) {
        (None, 0) => {}
        (None, _) => anyhow::bail!(
            "template alias revision conflict: expected {}, but alias does not exist",
            expected_revision
        ),
        (Some(_), 0) => anyhow::bail!(
            "template alias revision conflict: expected a new alias, but one already exists"
        ),
        (Some(stored), expected) if stored.revision != expected => anyhow::bail!(
            "template alias revision conflict: expected {}, found {}",
            expected,
            stored.revision
        ),
        (Some(_), _) => {}
    }
    Ok(current)
}

fn write_alias(
    store: &GraphStore,
    alias: TemplateAlias,
    expected_revision: u64,
) -> Result<Stored<TemplateAlias>> {
    if expected_revision == 0 {
        store.put_alias(CasWrite::create(alias))
    } else {
        store.put_alias(CasWrite::update(alias, expected_revision))
    }
}

fn require_completed_run(
    store: &GraphStore,
    run_id: &str,
) -> Result<Stored<super::model::GraphRun>> {
    require_nonempty("run_id", run_id)?;
    let run = store
        .get_run(run_id)?
        .ok_or_else(|| anyhow::anyhow!("validation run '{run_id}' does not exist"))?;
    if run.value.status != GraphRunStatus::Completed {
        anyhow::bail!(
            "validation run '{}' is {:?}, not completed",
            run_id,
            run.value.status
        );
    }
    Ok(run)
}

fn validate_candidate_run(
    store: &GraphStore,
    candidate: &TemplateCandidate,
    run_id: &str,
) -> Result<()> {
    let run = require_completed_run(store, run_id)?;
    let provenance = run.value.candidate_test.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "validation run '{run_id}' was not created by the candidate test-run surface"
        )
    })?;
    if provenance.candidate_id != candidate.candidate_id {
        anyhow::bail!(
            "validation run '{run_id}' belongs to candidate '{}', not '{}'",
            provenance.candidate_id,
            candidate.candidate_id
        );
    }
    if provenance.revision != candidate.revision {
        anyhow::bail!(
            "validation run '{run_id}' exercised candidate revision {}, not current revision {}",
            provenance.revision,
            candidate.revision
        );
    }
    let expected_content_hash = candidate_content_hash(candidate)?;
    if provenance.content_hash != expected_content_hash {
        anyhow::bail!(
            "validation run '{run_id}' candidate content hash does not match current revision {}",
            candidate.revision
        );
    }
    validate_schema_instance(
        "candidate input",
        &candidate.input_schema,
        &run.value.inputs,
    )?;

    let plan = store
        .get_plan(run_id, run.value.active_plan_revision)?
        .ok_or_else(|| anyhow::anyhow!("validation run '{run_id}' has no active plan"))?;
    let mut expected = candidate.proposed_graph.clone();
    let mut actual = plan.value.graph;
    materialize_node_input_bindings(&mut expected, &run.value.inputs)?;
    materialize_node_input_bindings(&mut actual, &run.value.inputs)?;
    redact_graph(&mut actual, Some(&run.value.inputs))?;
    if actual != expected {
        anyhow::bail!(
            "validation run '{run_id}' executed a different graph than candidate revision {}",
            candidate.revision
        );
    }

    let mut public_state = run.value.state.clone();
    if let Some(object) = public_state.as_object_mut() {
        object.remove("_graph");
    }
    validate_schema_instance("candidate state", &candidate.state_schema, &public_state)?;
    let output = graph_output(&candidate.proposed_graph, &run.value.state);
    validate_schema_instance("candidate output", &candidate.output_schema, &output)
}

fn materialize_node_input_bindings(graph: &mut GraphDefinition, inputs: &Value) -> Result<()> {
    for node in &mut graph.nodes {
        for binding in &mut node.input_bindings {
            let ValueBinding::Input { pointer } = &binding.value else {
                continue;
            };
            let value = if pointer.is_empty() {
                inputs.clone()
            } else {
                inputs.pointer(pointer).cloned().ok_or_else(|| {
                    anyhow::anyhow!("candidate input pointer '{pointer}' did not resolve")
                })?
            };
            binding.value = ValueBinding::Literal { value };
        }
    }
    Ok(())
}

fn graph_output(graph: &GraphDefinition, state: &Value) -> Value {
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

fn validate_schema_instance(label: &str, schema: &Value, instance: &Value) -> Result<()> {
    let validator = jsonschema::Validator::new(schema)
        .map_err(|error| anyhow::anyhow!("{label} schema is invalid: {error}"))?;
    validator
        .validate(instance)
        .map_err(|_| anyhow::anyhow!("{label} does not satisfy its JSON Schema"))
}

fn derive_required_permissions(graph: &GraphDefinition) -> Vec<String> {
    sorted_unique(
        graph
            .nodes
            .iter()
            .flat_map(|node| node.required_permissions.iter().cloned())
            .collect(),
    )
}

fn merge_required_permissions(graph: &GraphDefinition, supplied: Vec<String>) -> Vec<String> {
    sorted_unique(
        supplied
            .into_iter()
            .chain(derive_required_permissions(graph))
            .collect(),
    )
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
            if hash.trim().is_empty() {
                anyhow::bail!("toolSchemaHashes: hash for '{tool_name}' must not be empty");
            }
            *tool_schema_hash = Some(hash.clone());
        }
    }
    Ok(())
}

fn verify_tool_schema_hashes(
    graph: &GraphDefinition,
    supplied: &BTreeMap<String, String>,
) -> Result<()> {
    let mut graph_tools = BTreeSet::new();
    for node in &graph.nodes {
        let NodeKind::Tool {
            tool_name,
            tool_schema_hash,
        } = &node.kind
        else {
            continue;
        };
        graph_tools.insert(tool_name.clone());
        let hash = tool_schema_hash.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "toolSchemaHashes: node '{}' tool '{}' has no pinned contract hash",
                node.node_id,
                tool_name
            )
        })?;
        match supplied.get(tool_name) {
            Some(candidate_hash) if candidate_hash == hash => {}
            Some(_) => anyhow::bail!(
                "toolSchemaHashes: hash for '{}' does not match node '{}'",
                tool_name,
                node.node_id
            ),
            None => anyhow::bail!(
                "toolSchemaHashes: missing hash for '{}' from node '{}'",
                tool_name,
                node.node_id
            ),
        }
    }
    if let Some(extra) = supplied
        .keys()
        .find(|tool_name| !graph_tools.contains(*tool_name))
    {
        anyhow::bail!(
            "toolSchemaHashes: '{}' is not used by the candidate graph",
            extra
        );
    }
    Ok(())
}

fn sorted_unique(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .filter(|value| !value.trim().is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn is_secret_key(key: &str) -> bool {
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

fn next_revision(current: u64, label: &str) -> Result<u64> {
    current
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("{label} revision overflow"))
}

fn require_nonempty(label: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        anyhow::bail!("{label} must not be empty");
    }
    Ok(())
}

fn empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::runtime::graph::model::{
        EffectClass, GraphLimits, GraphNode, GraphRun, NodeInputBinding, PlanRevision,
        PlanRevisionReason, RetryPolicy, RunEvent, RunEventKind,
    };
    use crate::runtime::store::RuntimeStore;

    fn setup() -> (tempfile::TempDir, GraphStore, TemplateManager) {
        let temp = tempfile::tempdir().unwrap();
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("store")).unwrap());
        let store = GraphStore::new(runtime);
        let manager = TemplateManager::new(store.clone());
        (temp, store, manager)
    }

    fn source_graph(graph_id: &str, query: &str) -> GraphDefinition {
        GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: graph_id.to_string(),
            entry_node_id: "work".to_string(),
            terminal_node_ids: vec!["work".to_string()],
            nodes: vec![GraphNode {
                node_id: "work".to_string(),
                kind: NodeKind::OpaqueLegacy {
                    adapter: "test.adapter".to_string(),
                    config: json!({"safe": "visible"}),
                },
                effect_class: EffectClass::NonIdempotentWrite,
                input_bindings: vec![
                    NodeInputBinding {
                        target_pointer: "/query".to_string(),
                        value: ValueBinding::Literal {
                            value: json!(query),
                        },
                    },
                    NodeInputBinding {
                        target_pointer: "/options".to_string(),
                        value: ValueBinding::Literal {
                            value: json!({"safe": "still-visible"}),
                        },
                    },
                ],
                output_pointer: None,
                idempotency_key: None,
                retry_policy: RetryPolicy::default(),
                timeout_ms: None,
                required_permissions: vec!["network".to_string()],
                postcondition: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        }
    }

    fn persist_completed_run(store: &GraphStore, run_id: &str, query: &str, now_ts: u64) {
        let graph = source_graph(&format!("graph-{run_id}"), query);
        persist_completed_run_with_graph(store, run_id, query, now_ts, graph);
    }

    fn persist_completed_run_with_graph(
        store: &GraphStore,
        run_id: &str,
        query: &str,
        now_ts: u64,
        graph: GraphDefinition,
    ) {
        persist_completed_run_with_provenance(store, run_id, query, now_ts, graph, None);
    }

    fn persist_completed_run_with_provenance(
        store: &GraphStore,
        run_id: &str,
        query: &str,
        now_ts: u64,
        graph: GraphDefinition,
        candidate_test: Option<CandidateTestRef>,
    ) {
        let run = GraphRun {
            context: Default::default(),
            schema_version: GRAPH_SCHEMA_VERSION,
            run_id: run_id.to_string(),
            thread_id: format!("thread-{run_id}"),
            parent_run_id: None,
            parent_execution_id: None,
            template: None,
            candidate_test,
            active_plan_revision: 1,
            status: GraphRunStatus::Completed,
            inputs: json!({
                "query": query,
                "password": "plain-credential"
            }),
            state: json!({}),
            state_revision: 0,
            ready_node_ids: Vec::new(),
            running_node_id: None,
            next_event_seq: 1,
            replan_count: 0,
            suspension: None,
            started_at_ts: now_ts,
            updated_at_ts: now_ts,
            completed_at_ts: Some(now_ts),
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
            content_hash: format!("source-{run_id}"),
            created_at_ts: now_ts,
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
            created_at_ts: now_ts,
        };
        store.create_run(run, plan, event).unwrap();
    }

    fn persist_candidate_test_run(
        store: &GraphStore,
        manager: &TemplateManager,
        candidate_id: &str,
        run_id: &str,
        query: &str,
        now_ts: u64,
    ) {
        let inputs = json!({
            "query": query,
            "password": "plain-credential"
        });
        let prepared = manager
            .prepare_candidate_test_run(candidate_id, &inputs)
            .unwrap();
        persist_completed_run_with_provenance(
            store,
            run_id,
            query,
            now_ts,
            prepared.graph,
            Some(prepared.provenance),
        );
    }

    fn create_draft(
        manager: &TemplateManager,
        candidate_id: &str,
        run_id: &str,
        now_ts: u64,
    ) -> Stored<TemplateCandidate> {
        let mut request =
            DraftCandidateRequest::new(candidate_id, run_id, "repeat this task", now_ts);
        request.parameterizations.push(InputParameterization {
            node_id: "work".to_string(),
            target_pointer: "/query".to_string(),
            input_pointer: "/query".to_string(),
            schema: None,
            required: true,
        });
        manager.create_draft_from_successful_run(request).unwrap()
    }

    fn validate_and_promote(
        store: &GraphStore,
        manager: &TemplateManager,
        candidate: Stored<TemplateCandidate>,
        test_run_id: &str,
        query: &str,
        template_id: &str,
        now_ts: u64,
    ) -> PromotionResult {
        persist_candidate_test_run(
            store,
            manager,
            &candidate.value.candidate_id,
            test_run_id,
            query,
            now_ts.saturating_sub(1),
        );
        let validated = manager
            .validate_candidate(
                &candidate.value.candidate_id,
                candidate.revision,
                vec![test_run_id.to_string()],
                now_ts,
            )
            .unwrap();
        assert_eq!(validated.value.status, TemplateCandidateStatus::Validated);
        manager
            .promote_candidate(PromotionRequest {
                candidate_id: validated.value.candidate_id.clone(),
                expected_candidate_revision: validated.revision,
                template_id: template_id.to_string(),
                name: "Reusable workflow".to_string(),
                description: "A tested workflow".to_string(),
                now_ts: now_ts + 1,
            })
            .unwrap()
    }

    #[test]
    fn draft_is_not_executable_and_secrets_are_redacted() {
        let (_temp, store, manager) = setup();
        let mut graph = source_graph("graph-run-one", "hello");
        let node = &mut graph.nodes[0];
        let NodeKind::OpaqueLegacy { config, .. } = &mut node.kind else {
            panic!("expected opaque source node");
        };
        *config = json!({
            "safe": "visible",
            "auth": {
                "apiKey": "sk-config",
                "nested": [{"password": "config-password"}],
            }
        });
        node.input_bindings[1].value = ValueBinding::Literal {
            value: json!({
                "headers": {
                    "Authorization": "Bearer embedded",
                },
                "safe": "still-visible",
            }),
        };
        node.input_bindings.push(NodeInputBinding {
            target_pointer: "/credential".to_string(),
            value: ValueBinding::Literal {
                value: json!("plain-credential"),
            },
        });
        persist_completed_run_with_graph(&store, "run-one", "hello", 10, graph);
        let draft = create_draft(&manager, "candidate-one", "run-one", 20);

        assert_eq!(draft.value.status, TemplateCandidateStatus::Draft);
        assert!(manager
            .resolve("reusable", TemplateSelector::Active)
            .is_err());
        assert!(manager
            .promote_candidate(PromotionRequest {
                candidate_id: draft.value.candidate_id.clone(),
                expected_candidate_revision: draft.revision,
                template_id: "reusable".to_string(),
                name: "Reusable workflow".to_string(),
                description: String::new(),
                now_ts: 21,
            })
            .is_err());

        let node = &draft.value.proposed_graph.nodes[0];
        let NodeKind::OpaqueLegacy { config, .. } = &node.kind else {
            panic!("expected opaque source node");
        };
        assert_eq!(config.pointer("/auth/apiKey"), Some(&json!(REDACTED)));
        assert_eq!(
            config.pointer("/auth/nested/0/password"),
            Some(&json!(REDACTED))
        );
        assert_eq!(config.pointer("/safe"), Some(&json!("visible")));
        assert_eq!(
            node.input_bindings[0].value,
            ValueBinding::Input {
                pointer: "/query".to_string()
            }
        );
        let ValueBinding::Literal { value } = &node.input_bindings[1].value else {
            panic!("expected literal options");
        };
        assert_eq!(
            value.pointer("/headers/Authorization"),
            Some(&json!(REDACTED))
        );
        assert_eq!(
            node.input_bindings[2].value,
            ValueBinding::Literal {
                value: json!(REDACTED)
            }
        );
        assert_eq!(
            draft.value.input_schema.pointer("/properties/query/type"),
            Some(&json!("string"))
        );
        assert_eq!(
            draft.value.input_schema.pointer("/required/0"),
            Some(&json!("query"))
        );

        let rejected = manager
            .validate_candidate(
                "candidate-one",
                draft.revision,
                vec!["run-one".to_string()],
                21,
            )
            .unwrap();
        assert_eq!(rejected.value.status, TemplateCandidateStatus::Rejected);
        assert!(rejected
            .value
            .validation_reports
            .last()
            .unwrap()
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.contains("unresolved redacted credentials")));
    }

    #[test]
    fn candidate_test_run_requires_current_unpromoted_graph_and_valid_inputs() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let draft = create_draft(&manager, "candidate-one", "run-one", 20);

        let prepared = manager
            .prepare_candidate_test_run(
                "candidate-one",
                &json!({"query": "different", "password": "not-used"}),
            )
            .unwrap();
        assert_eq!(prepared.graph, draft.value.proposed_graph);
        assert_eq!(prepared.provenance.candidate_id, "candidate-one");
        assert_eq!(prepared.provenance.revision, draft.revision);
        assert_eq!(
            prepared.provenance.content_hash,
            candidate_content_hash(&draft.value).unwrap()
        );
        assert!(manager
            .prepare_candidate_test_run("missing", &json!({"query": "x"}))
            .is_err());
    }

    #[test]
    fn discovery_origin_run_cannot_bypass_candidate_test_provenance() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let draft = create_draft(&manager, "candidate-one", "run-one", 20);

        let rejected = manager
            .validate_candidate(
                "candidate-one",
                draft.revision,
                vec!["run-one".to_string()],
                21,
            )
            .unwrap();
        assert_eq!(rejected.value.status, TemplateCandidateStatus::Rejected);
        assert!(rejected
            .value
            .validation_reports
            .last()
            .unwrap()
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.contains("candidate test-run surface")));
    }

    #[test]
    fn candidate_validation_rejects_test_evidence_from_an_older_revision() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let draft = create_draft(&manager, "candidate-one", "run-one", 20);
        persist_candidate_test_run(
            &store,
            &manager,
            "candidate-one",
            "candidate-test-r1",
            "different",
            21,
        );
        let updated = manager
            .update_candidate(
                "candidate-one",
                draft.revision,
                CandidatePatch {
                    intent: Some("updated reusable intent".to_string()),
                    ..CandidatePatch::default()
                },
                22,
            )
            .unwrap();

        let rejected = manager
            .validate_candidate(
                "candidate-one",
                updated.revision,
                vec!["candidate-test-r1".to_string()],
                23,
            )
            .unwrap();

        assert_eq!(rejected.value.status, TemplateCandidateStatus::Rejected);
        assert!(rejected
            .value
            .validation_reports
            .last()
            .unwrap()
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.contains("not current revision")));
    }

    #[test]
    fn manual_promotion_creates_immutable_monotonic_versions_without_activation() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let first = create_draft(&manager, "candidate-one", "run-one", 20);
        let promoted_one = validate_and_promote(
            &store,
            &manager,
            first,
            "candidate-test-one",
            "different",
            "reusable",
            30,
        );

        assert_eq!(promoted_one.version.value.version, 1);
        assert_eq!(
            promoted_one.candidate.value.status,
            TemplateCandidateStatus::Promoted
        );
        assert!(manager
            .resolve("reusable", TemplateSelector::Active)
            .is_err());
        assert_eq!(
            manager
                .resolve("reusable", TemplateSelector::Version(1))
                .unwrap()
                .value
                .content_hash,
            promoted_one.version.value.content_hash
        );
        assert_eq!(
            template_content_hash(&promoted_one.version.value).unwrap(),
            promoted_one.version.value.content_hash
        );
        let mut same_content_different_provenance = promoted_one.version.value.clone();
        same_content_different_provenance.version = 99;
        same_content_different_provenance.created_at_ts = 999;
        same_content_different_provenance.published_at_ts = 1_000;
        same_content_different_provenance.origin_run_ids = vec!["another-run".to_string()];
        assert_eq!(
            template_content_hash(&same_content_different_provenance).unwrap(),
            promoted_one.version.value.content_hash
        );

        let mut replacement = promoted_one.version.value.clone();
        replacement.description = "mutated".to_string();
        assert!(store.create_template_version(replacement).is_err());

        persist_completed_run(&store, "run-two", "world", 40);
        let second = create_draft(&manager, "candidate-two", "run-two", 50);
        let promoted_two = validate_and_promote(
            &store,
            &manager,
            second,
            "candidate-test-two",
            "another",
            "reusable",
            60,
        );
        assert_eq!(promoted_two.version.value.version, 2);
        assert_eq!(
            store
                .list_template_versions("reusable")
                .unwrap()
                .into_iter()
                .map(|version| version.value.version)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn candidate_updates_and_validation_reports_are_revision_guarded() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let draft = create_draft(&manager, "candidate-one", "run-one", 20);

        assert!(manager
            .update_candidate(
                "candidate-one",
                draft.revision + 1,
                CandidatePatch::default(),
                21,
            )
            .is_err());
        let updated = manager
            .update_candidate(
                "candidate-one",
                draft.revision,
                CandidatePatch {
                    intent: Some("repeat this tested task".to_string()),
                    ..CandidatePatch::default()
                },
                22,
            )
            .unwrap();
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.value.status, TemplateCandidateStatus::Draft);

        persist_candidate_test_run(
            &store,
            &manager,
            "candidate-one",
            "candidate-test-one",
            "different",
            23,
        );
        let validated = manager
            .validate_candidate(
                "candidate-one",
                updated.revision,
                vec!["candidate-test-one".to_string()],
                23,
            )
            .unwrap();
        assert_eq!(validated.revision, 3);
        assert_eq!(validated.value.status, TemplateCandidateStatus::Validated);
        let report = validated.value.validation_reports.last().unwrap();
        assert!(report.passed);
        assert!(report.validator.ends_with("candidate-r3"));
        assert_eq!(report.tested_run_ids, vec!["candidate-test-one"]);
        assert!(manager
            .validate_candidate("candidate-one", updated.revision, Vec::new(), 24)
            .is_err());
    }

    #[test]
    fn active_alias_uses_cas_and_can_rollback_then_disable() {
        let (_temp, store, manager) = setup();
        persist_completed_run(&store, "run-one", "hello", 10);
        let first = create_draft(&manager, "candidate-one", "run-one", 20);
        validate_and_promote(
            &store,
            &manager,
            first,
            "candidate-test-one",
            "different",
            "reusable",
            30,
        );
        persist_completed_run(&store, "run-two", "world", 40);
        let second = create_draft(&manager, "candidate-two", "run-two", 50);
        validate_and_promote(
            &store,
            &manager,
            second,
            "candidate-test-two",
            "another",
            "reusable",
            60,
        );

        let alias_v1 = manager.set_active_alias("reusable", 1, 0, 70).unwrap();
        assert_eq!(alias_v1.revision, 1);
        assert!(manager.set_active_alias("reusable", 2, 0, 71).is_err());
        let alias_v2 = manager
            .set_active_alias("reusable", 2, alias_v1.revision, 72)
            .unwrap();
        assert_eq!(
            manager
                .resolve("reusable", TemplateSelector::Active)
                .unwrap()
                .value
                .version,
            2
        );

        let rolled_back = manager
            .rollback_alias("reusable", 1, alias_v2.revision, 73)
            .unwrap();
        assert_eq!(rolled_back.value.active_version, Some(1));
        assert_eq!(
            manager
                .resolve("reusable", TemplateSelector::Active)
                .unwrap()
                .value
                .version,
            1
        );

        let disabled = manager
            .disable_active_alias("reusable", rolled_back.revision, 74)
            .unwrap();
        assert_eq!(disabled.value.active_version, None);
        assert_eq!(disabled.value.disabled_versions, vec![1]);
        assert!(manager
            .resolve("reusable", TemplateSelector::Active)
            .is_err());
        assert!(manager
            .resolve("reusable", TemplateSelector::Version(1))
            .is_err());
        assert_eq!(
            manager
                .resolve("reusable", TemplateSelector::Version(2))
                .unwrap()
                .value
                .version,
            2
        );
    }
}
