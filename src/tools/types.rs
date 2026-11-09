//! Tool type system.
//!
//! A `Tool` is the unit of tool definition: name, description, input schema,
//! owning feature, effect metadata, and the handler that executes it.

use std::sync::Arc;

use crate::features::{FeatureId, FeatureScopeId, FeatureSnapshot};
use crate::runtime::graph::model::EffectClass;
use crate::runtime::run::RunContext;

pub const MEMORY_EXPOSURE_SCHEMA_VERSION: u32 = 1;
pub const MAX_MEMORY_EXPOSURE_FIELDS: usize = 32;
pub const MAX_MEMORY_EXPOSURE_BYTES: usize = 8 * 1024;
pub const MAX_MEMORY_EXPOSURE_POINTER_BYTES: usize = 256;

/// Exact, replayable allowlist for values a tool permits Dream/Lawyer to see.
///
/// Fields are RFC 6901 JSON Pointers evaluated independently against the
/// invocation arguments, successful result, and structured error value. An
/// empty list exposes no values. The projection layer applies an additional
/// sensitivity filter; an allowlist is permission, never a guarantee that a
/// value will cross the provider boundary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MemoryExposureContract {
    schema_version: u32,
    argument_fields: Vec<String>,
    result_fields: Vec<String>,
    error_fields: Vec<String>,
    max_bytes: usize,
}

impl MemoryExposureContract {
    pub fn none() -> Self {
        Self {
            schema_version: MEMORY_EXPOSURE_SCHEMA_VERSION,
            argument_fields: Vec::new(),
            result_fields: Vec::new(),
            error_fields: Vec::new(),
            max_bytes: MAX_MEMORY_EXPOSURE_BYTES,
        }
    }

    pub fn json_pointers(
        argument_fields: Vec<String>,
        result_fields: Vec<String>,
        error_fields: Vec<String>,
        max_bytes: usize,
    ) -> anyhow::Result<Self> {
        let contract = Self {
            schema_version: MEMORY_EXPOSURE_SCHEMA_VERSION,
            argument_fields,
            result_fields,
            error_fields,
            max_bytes,
        };
        contract.validate()?;
        Ok(contract)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.schema_version == MEMORY_EXPOSURE_SCHEMA_VERSION,
            "unsupported memory exposure schema version"
        );
        anyhow::ensure!(
            self.max_bytes > 0 && self.max_bytes <= MAX_MEMORY_EXPOSURE_BYTES,
            "memory exposure byte bound must be in 1..={MAX_MEMORY_EXPOSURE_BYTES}"
        );
        let field_count =
            self.argument_fields.len() + self.result_fields.len() + self.error_fields.len();
        anyhow::ensure!(
            field_count <= MAX_MEMORY_EXPOSURE_FIELDS,
            "memory exposure cannot allow more than {MAX_MEMORY_EXPOSURE_FIELDS} fields"
        );
        validate_json_pointers(&self.argument_fields, "argument")?;
        validate_json_pointers(&self.result_fields, "result")?;
        validate_json_pointers(&self.error_fields, "error")?;
        Ok(())
    }

    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    pub fn argument_fields(&self) -> &[String] {
        &self.argument_fields
    }

    pub fn result_fields(&self) -> &[String] {
        &self.result_fields
    }

    pub fn error_fields(&self) -> &[String] {
        &self.error_fields
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

impl Default for MemoryExposureContract {
    fn default() -> Self {
        Self::none()
    }
}

fn validate_json_pointers(pointers: &[String], label: &str) -> anyhow::Result<()> {
    let mut unique = std::collections::BTreeSet::new();
    let mut total_bytes = 0_usize;
    for pointer in pointers {
        anyhow::ensure!(
            !pointer.is_empty() && pointer.starts_with('/'),
            "memory exposure {label} field must be a non-root JSON Pointer"
        );
        anyhow::ensure!(
            pointer.len() <= MAX_MEMORY_EXPOSURE_POINTER_BYTES,
            "memory exposure {label} JSON Pointer exceeds {MAX_MEMORY_EXPOSURE_POINTER_BYTES} bytes"
        );
        total_bytes = total_bytes.saturating_add(pointer.len());
        anyhow::ensure!(
            total_bytes <= MAX_MEMORY_EXPOSURE_BYTES,
            "memory exposure {label} JSON Pointers exceed {MAX_MEMORY_EXPOSURE_BYTES} bytes"
        );
        let bytes = pointer.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'~' {
                anyhow::ensure!(
                    index + 1 < bytes.len() && matches!(bytes[index + 1], b'0' | b'1'),
                    "memory exposure {label} field contains an invalid JSON Pointer escape"
                );
                index += 2;
            } else {
                index += 1;
            }
        }
        anyhow::ensure!(
            unique.insert(pointer),
            "memory exposure {label} fields contain a duplicate JSON Pointer"
        );
    }
    Ok(())
}

/// Typed invocation context passed to `ToolSetSnapshot::execute`.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvocationContext {
    #[serde(skip)]
    pub(crate) user_turn: Option<crate::runtime::context::UserTurnHandle>,
    #[serde(skip)]
    pub(crate) execution: Option<crate::runtime::execution::ExecutionHandle>,
    #[serde(skip)]
    pub feature_scope: FeatureScopeId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunContext>,
    /// Durable graph-execution metadata. This is absent for ordinary chat and
    /// legacy workflow calls, preserving their existing invocation contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphToolInvocationContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    /// Only a successful scoped dispatch attaches this immutable topology.
    /// Nested actions inherit the same visible definitions and handlers.
    #[serde(skip)]
    dispatch_snapshot: Option<crate::tools::registry::ToolSetSnapshot>,
}

impl ToolInvocationContext {
    pub fn new(feature_scope: FeatureScopeId, features: &FeatureSnapshot) -> Self {
        Self {
            feature_scope,
            execution: None,
            user_turn: None,
            feature_digest: Some(features.digest.clone()),
            run: None,
            graph: None,
            invocation_id: None,
            dispatch_snapshot: None,
        }
    }

    pub fn global(features: &FeatureSnapshot) -> Self {
        Self::new(FeatureScopeId::GLOBAL, features)
    }

    pub(crate) fn from_snapshot(scope: FeatureScopeId, feature_digest: &str) -> Self {
        Self {
            feature_scope: scope,
            execution: None,
            user_turn: None,
            feature_digest: Some(feature_digest.to_string()),
            run: None,
            graph: None,
            invocation_id: None,
            dispatch_snapshot: None,
        }
    }

    /// The outer dispatch's validated, immutable tool topology. Action
    /// wrappers use it for both nested definition lookup and execution.
    /// A newly constructed invocation has no dispatch snapshot.
    pub fn tool_snapshot(&self) -> Option<&crate::tools::registry::ToolSetSnapshot> {
        self.dispatch_snapshot.as_ref()
    }

    pub(super) fn with_tool_snapshot(
        mut self,
        snapshot: crate::tools::registry::ToolSetSnapshot,
    ) -> Self {
        self.dispatch_snapshot = Some(snapshot);
        self
    }

    pub fn with_run(mut self, run: RunContext) -> Self {
        self.run = Some(run);
        self
    }

    pub(crate) fn with_execution(
        mut self,
        execution: Option<crate::runtime::execution::ExecutionHandle>,
    ) -> Self {
        self.execution = execution;
        self
    }

    pub fn with_invocation_id(mut self, id: impl Into<String>) -> Self {
        self.invocation_id = Some(id.into());
        self
    }

    pub fn with_graph(mut self, graph: GraphToolInvocationContext) -> Self {
        self.graph = Some(graph);
        self
    }

    pub fn run_id(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.run_id.as_str())
    }

    pub fn graph_node_execution_id(&self) -> Option<&str> {
        self.graph
            .as_ref()
            .map(|graph| graph.node_execution_id.as_str())
    }

    pub fn idempotency_key(&self) -> Option<&str> {
        self.graph
            .as_ref()
            .map(|graph| graph.idempotency_key.as_str())
            .or(self.invocation_id.as_deref())
    }

    pub fn graph_attempt(&self) -> Option<u32> {
        self.graph.as_ref().map(|graph| graph.attempt)
    }
}

/// Stable execution identity supplied by the graph runtime to a tool.
///
/// The idempotency key remains stable across attempts of the same logical
/// node. `attempt` identifies the current durable node attempt and is intended
/// for observability, not for deriving a new effect identity.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphToolInvocationContext {
    pub node_execution_id: String,
    pub idempotency_key: String,
    pub attempt: u32,
}

impl GraphToolInvocationContext {
    pub fn new(
        node_execution_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        attempt: u32,
    ) -> Self {
        Self {
            node_execution_id: node_execution_id.into(),
            idempotency_key: idempotency_key.into(),
            attempt,
        }
    }
}

/// Persisted with a work-scoped tool's effect contract. This describes effects
/// for delegation and restart; possession of a role by itself grants nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkToolRole {
    Local,
    Source,
    ChildExecution,
    ExternalWrite,
    #[serde(other)]
    Unknown,
}
impl WorkToolRole {
    pub(crate) fn delegatable(self) -> bool {
        matches!(self, Self::Source | Self::ExternalWrite)
    }
    // Only used to interpret receipts/child manifests written before roles existed.
    pub(crate) fn legacy(name: &str) -> Self {
        match name {
            "context" | "read_file" | "web_search" | "web_fetch" | "project_list"
            | "project_read" => Self::Source,
            "work_graph" | "delegate" => Self::ChildExecution,
            "project_edit" | "project_write" | "shell" => Self::ExternalWrite,
            "code_evidence" | "work_save_artifact" | "work_report" | "work_request_input" => {
                Self::Local
            }
            _ => Self::Unknown,
        }
    }
}

/// Explicit external-effect contract for a tool.
///
/// `effect_class` controls retry safety. The capability flags describe which
/// recovery operations the handler actually understands; they must not be
/// inferred from the tool name or permission tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ToolEffectContract {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_role: Option<WorkToolRole>,
    pub effect_class: EffectClass,
    pub supports_idempotency_key: bool,
    pub supports_reconciliation: bool,
    pub supports_compensation: bool,
}

impl ToolEffectContract {
    pub const fn new(effect_class: EffectClass) -> Self {
        Self {
            effect_class,
            work_role: None,
            supports_idempotency_key: false,
            supports_reconciliation: false,
            supports_compensation: false,
        }
    }

    pub const fn pure() -> Self {
        Self::new(EffectClass::Pure)
    }

    pub const fn read_only() -> Self {
        Self::new(EffectClass::ReadOnly)
    }

    pub const fn idempotent_write() -> Self {
        Self::new(EffectClass::IdempotentWrite)
    }

    pub const fn non_idempotent_write() -> Self {
        Self::new(EffectClass::NonIdempotentWrite)
    }

    pub const fn with_idempotency_key_support(mut self) -> Self {
        self.supports_idempotency_key = true;
        self
    }

    pub const fn with_reconciliation_support(mut self) -> Self {
        self.supports_reconciliation = true;
        self
    }

    pub const fn with_compensation_support(mut self) -> Self {
        self.supports_compensation = true;
        self
    }

    pub const fn is_automatic_retry_safe(self) -> bool {
        !matches!(self.effect_class, EffectClass::NonIdempotentWrite)
    }

    /// Whether a graph node's declaration is at least as conservative as the
    /// tool's actual contract. A caller may deliberately over-declare risk
    /// (for example, treating an unknown legacy tool as non-idempotent), but
    /// it must never under-declare it.
    pub const fn accepts_graph_declaration(self, declared: EffectClass) -> bool {
        effect_risk(declared) >= effect_risk(self.effect_class)
    }
}

const fn effect_risk(effect_class: EffectClass) -> u8 {
    match effect_class {
        EffectClass::Pure => 0,
        EffectClass::ReadOnly => 1,
        EffectClass::IdempotentWrite => 2,
        EffectClass::NonIdempotentWrite => 3,
    }
}

/// Missing effect metadata must fail safe. Dynamic/third-party integrations
/// are treated as arbitrary writes until they declare a narrower contract.
impl Default for ToolEffectContract {
    fn default() -> Self {
        Self::non_idempotent_write()
    }
}

/// Durable result of one tool attempt, classified at the execution boundary.
///
/// Failure variants distinguish calls rejected before a handler ran from calls
/// whose external effect is either proven absent or cannot be known safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolOutcome {
    Succeeded,
    RejectedBeforeDispatch,
    FailedNoEffect,
    EffectUnknown,
}

impl ToolOutcome {
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Succeeded)
    }

    pub const fn dispatched_failure(effect: ToolEffectContract) -> Self {
        match effect.effect_class {
            EffectClass::Pure | EffectClass::ReadOnly => Self::FailedNoEffect,
            EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite => Self::EffectUnknown,
        }
    }
}

/// A trusted handler may use this only before performing any effects. Ordinary
/// handler errors remain uncertain for writes; messages never determine outcome.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct NoToolEffect(#[source] anyhow::Error);

impl NoToolEffect {
    pub(crate) fn new(error: impl Into<anyhow::Error>) -> Self {
        Self(error.into())
    }
}

/// Async handler trait — the actual logic a tool executes.
#[async_trait::async_trait]
pub trait ToolHandler: Send + Sync {
    /// Frontend tools are visible only to a live admitted human root turn.
    fn requires_user_turn(&self) -> bool {
        false
    }

    /// Arguments that identify an external effect. Implementations normalize
    /// the same defaults as execution and omit execution-only controls.
    fn effect_input(&self, input: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
        Ok(input.clone())
    }

    /// Trusted provenance for copied context content. Ordinary external
    /// observations have no dependency on previously stored context records.
    async fn execute_with_sources(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        Ok(DerivedToolOutput {
            value: self.execute(input, context).await?,
            sources: Vec::new(),
        })
    }

    async fn execute(
        &self,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value>;
}

/// A single tool: schema, owning feature, effect metadata, and handler.
///
/// Agent scopes determine which feature contributions are visible, so
/// execution has no separate permission lookup.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// JSON Schema for the successful handler value. Graph plans pin the
    /// combined input/output contract hash and validate this schema after
    /// dispatch.
    pub output_schema: serde_json::Value,
    pub feature: FeatureId,
    pub effect: ToolEffectContract,
    pub memory_exposure: MemoryExposureContract,
    pub handler: Arc<dyn ToolHandler>,
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("output_schema", &self.output_schema)
            .field("feature", &self.feature)
            .field("effect", &self.effect)
            .field("memory_exposure", &self.memory_exposure)
            .finish()
    }
}

/// Result of a tool execution.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub context_sources: Vec<mmdb::context::RecordPin>,
    pub success: bool,
    pub output: serde_json::Value,
    pub outcome: ToolOutcome,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DerivedToolOutput {
    pub value: serde_json::Value,
    pub sources: Vec<mmdb::context::RecordPin>,
}

pub(crate) fn merge_context_sources(
    target: &mut Vec<mmdb::context::RecordPin>,
    sources: impl IntoIterator<Item = mmdb::context::RecordPin>,
) -> anyhow::Result<()> {
    for pin in sources {
        if !target.contains(&pin) {
            anyhow::ensure!(
                target.len() < mmdb::context::MAX_CONTEXT_SOURCES - 1,
                "derived content exceeds the source dependency budget"
            );
            target.push(pin);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_contract_defaults_to_fail_safe_non_idempotent_write() {
        let effect = ToolEffectContract::default();
        assert_eq!(effect.effect_class, EffectClass::NonIdempotentWrite);
        assert!(!effect.is_automatic_retry_safe());
        assert!(!effect.supports_idempotency_key);
        assert!(!effect.supports_reconciliation);
        assert!(!effect.supports_compensation);
    }

    #[test]
    fn graph_context_exposes_stable_effect_identity() {
        let context =
            ToolInvocationContext::global(&crate::features::standard_snapshot()).with_graph(
                GraphToolInvocationContext::new("execution-1", "effect-1", 2),
            );

        assert_eq!(context.graph_node_execution_id(), Some("execution-1"));
        assert_eq!(context.idempotency_key(), Some("effect-1"));
        assert_eq!(context.graph_attempt(), Some(2));
    }

    #[test]
    fn effect_capabilities_are_explicit_and_serializable() {
        let effect = ToolEffectContract::idempotent_write()
            .with_idempotency_key_support()
            .with_reconciliation_support()
            .with_compensation_support();
        let encoded = serde_json::to_value(effect).unwrap();

        assert_eq!(encoded["effectClass"], "idempotentWrite");
        assert_eq!(encoded["supportsIdempotencyKey"], true);
        assert_eq!(encoded["supportsReconciliation"], true);
        assert_eq!(encoded["supportsCompensation"], true);
        assert!(effect.is_automatic_retry_safe());
    }

    #[test]
    fn graph_may_overdeclare_but_never_underdeclare_tool_effects() {
        assert!(ToolEffectContract::read_only()
            .accepts_graph_declaration(EffectClass::NonIdempotentWrite));
        assert!(ToolEffectContract::idempotent_write()
            .accepts_graph_declaration(EffectClass::IdempotentWrite));
        assert!(!ToolEffectContract::non_idempotent_write()
            .accepts_graph_declaration(EffectClass::ReadOnly));
        assert!(!ToolEffectContract::read_only().accepts_graph_declaration(EffectClass::Pure));
    }

    #[test]
    fn tool_outcomes_serialize_and_preserve_dispatch_uncertainty() {
        assert_eq!(
            serde_json::to_value(ToolOutcome::RejectedBeforeDispatch).unwrap(),
            "rejectedBeforeDispatch"
        );
        assert_eq!(
            ToolOutcome::dispatched_failure(ToolEffectContract::read_only()),
            ToolOutcome::FailedNoEffect
        );
        assert_eq!(
            ToolOutcome::dispatched_failure(ToolEffectContract::idempotent_write()),
            ToolOutcome::EffectUnknown
        );
    }

    #[test]
    fn memory_exposure_is_default_deny_and_rejects_ambiguous_pointers() {
        let none = MemoryExposureContract::default();
        assert!(none.argument_fields().is_empty());
        assert!(none.result_fields().is_empty());
        assert!(none.error_fields().is_empty());

        assert!(
            MemoryExposureContract::json_pointers(vec!["".into()], vec![], vec![], 128).is_err()
        );
        assert!(
            MemoryExposureContract::json_pointers(vec!["/a~2b".into()], vec![], vec![], 128)
                .is_err()
        );
        assert!(MemoryExposureContract::json_pointers(
            vec!["/same".into(), "/same".into()],
            vec![],
            vec![],
            128
        )
        .is_err());
        assert!(
            MemoryExposureContract::json_pointers(vec!["/safe".into()], vec![], vec![], 0).is_err()
        );
        assert!(MemoryExposureContract::json_pointers(
            vec!["/safe".into()],
            vec![],
            vec![],
            MAX_MEMORY_EXPOSURE_BYTES + 1
        )
        .is_err());
        assert!(MemoryExposureContract::json_pointers(
            vec![format!(
                "/{}",
                "x".repeat(MAX_MEMORY_EXPOSURE_POINTER_BYTES)
            )],
            vec![],
            vec![],
            128
        )
        .is_err());
    }

    #[test]
    fn memory_exposure_accepts_exact_rfc6901_pointer_escapes() {
        let contract = MemoryExposureContract::json_pointers(
            vec!["/place".into(), "/a~1b".into(), "/tilde~0key".into()],
            vec!["/weather/summary".into()],
            vec!["/code".into()],
            512,
        )
        .unwrap();
        assert_eq!(contract.schema_version(), MEMORY_EXPOSURE_SCHEMA_VERSION);
        assert_eq!(contract.max_bytes(), 512);
    }
}
