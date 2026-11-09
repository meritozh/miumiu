use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use miumiu_core::EffectClass;

pub const GRAPH_SCHEMA_VERSION: u32 = 2;

fn graph_schema_version() -> u32 {
    GRAPH_SCHEMA_VERSION
}

fn default_max_nodes() -> usize {
    128
}

fn default_max_fanout() -> usize {
    16
}

fn default_max_subgraph_depth() -> usize {
    4
}

fn default_max_replans() -> u32 {
    2
}

fn default_max_attempts() -> u32 {
    1
}

fn default_expand_items() -> usize {
    16
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GraphLimits {
    pub max_nodes: usize,
    pub max_fanout: usize,
    /// Maximum nesting depth when one graph invokes another as a subgraph.
    pub max_subgraph_depth: usize,
    pub max_replans: u32,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            max_nodes: default_max_nodes(),
            max_fanout: default_max_fanout(),
            max_subgraph_depth: default_max_subgraph_depth(),
            max_replans: default_max_replans(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphDefinition {
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub graph_id: String,
    pub entry_node_id: String,
    pub terminal_node_ids: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
    #[serde(default)]
    pub limits: GraphLimits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub node_id: String,
    #[serde(flatten)]
    pub kind: NodeKind,
    #[serde(default)]
    pub effect_class: EffectClass,
    #[serde(default)]
    pub input_bindings: Vec<NodeInputBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_pointer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<ValueBinding>,
    #[serde(default)]
    pub retry_policy: RetryPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postcondition: Option<Predicate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NodeKind {
    Tool {
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_schema_hash: Option<String>,
    },
    RestrictedAgent {
        prompt: String,
        #[serde(default)]
        allowed_tools: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_schema: Option<Value>,
    },
    Guard {
        predicate: Predicate,
    },
    Approval {
        prompt: String,
    },
    Expand {
        items: ValueBinding,
        item_name: String,
        #[serde(default = "default_expand_items")]
        max_items: usize,
    },
    Join {
        mode: JoinMode,
    },
    Subgraph {
        template_id: String,
        version: u64,
    },
    OpaqueLegacy {
        adapter: String,
        config: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JoinMode {
    All,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RetryPolicy {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    pub initial_backoff_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_ms: Option<u64>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            initial_backoff_ms: 0,
            max_backoff_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInputBinding {
    /// JSON Pointer into the node-local input object.
    pub target_pointer: String,
    pub value: ValueBinding,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "source",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ValueBinding {
    Literal { value: Value },
    Input { pointer: String },
    State { pointer: String },
    NodeOutput { node_id: String, pointer: String },
    ExpansionItem { item_name: String, pointer: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Predicate {
    Equals {
        left: ValueBinding,
        right: ValueBinding,
    },
    NotEquals {
        left: ValueBinding,
        right: ValueBinding,
    },
    GreaterThan {
        left: ValueBinding,
        right: ValueBinding,
    },
    GreaterThanOrEqual {
        left: ValueBinding,
        right: ValueBinding,
    },
    LessThan {
        left: ValueBinding,
        right: ValueBinding,
    },
    LessThanOrEqual {
        left: ValueBinding,
        right: ValueBinding,
    },
    Exists {
        value: ValueBinding,
    },
    Truthy {
        value: ValueBinding,
    },
    And {
        predicates: Vec<Predicate>,
    },
    Or {
        predicates: Vec<Predicate>,
    },
    Not {
        predicate: Box<Predicate>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEdge {
    pub edge_id: String,
    pub from_node_id: String,
    pub to_node_id: String,
    #[serde(default)]
    pub when: EdgeWhen,
    #[serde(default)]
    pub priority: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "condition",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum EdgeWhen {
    #[default]
    Always,
    Predicate {
        predicate: Predicate,
    },
    OnFailure {
        #[serde(default)]
        error_codes: Vec<String>,
    },
    OnApproval {
        approved: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRevision {
    #[serde(default)]
    pub context_refs: Vec<mmdb::context::RecordPin>,
    #[serde(default)]
    pub constraint_revision: u64,
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub run_id: String,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_revision: Option<u32>,
    pub reason: PlanRevisionReason,
    pub graph: GraphDefinition,
    pub content_hash: String,
    pub created_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PlanRevisionReason {
    Initial,
    Fallback {
        failed_node_id: String,
    },
    Replan {
        failed_node_id: String,
        explanation: String,
    },
    ContextChange {
        cause: ReplanCause,
        explanation: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReplanCause {
    ExecutionFailure {
        execution_id: String,
        node_id: String,
    },
    NewEvidence {
        execution_id: String,
        sources: Vec<mmdb::context::RecordPin>,
    },
    UserConstraints {
        revision: u64,
    },
}

/// Run-owned constraints and recovery pointers, independent of a template.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GraphContextState {
    pub goal: String,
    pub constraints: Vec<String>,
    pub constraint_revision: u64,
    pub constraint_sources: Vec<mmdb::context::RecordPin>,
    pub references: Vec<mmdb::context::RecordPin>,
    pub pending_change: Option<ReplanCause>,
    pub evidence_checked: Option<String>,
    /// A successful terminal leaf is not complete until this assessment settles.
    pub pending_evidence: Option<String>,
}

/// Only selected, bounded reference data is supplied to the planner.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PlannerContext {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<mmdb::context::RecordPin>,
    pub goal: String,
    pub constraints: Vec<String>,
    pub constraint_revision: u64,
    pub records: Vec<mmdb::context::ContextRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateRef {
    pub template_id: String,
    pub version: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphRunStatus {
    Planned,
    Running,
    Suspended,
    Replanning,
    Completed,
    Failed,
    Cancelled,
    EffectUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GraphSuspensionReason {
    Approval,
    EffectUnknown,
    FeatureUnavailable,
    IncompatibleTool,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphSuspension {
    pub reason: GraphSuspensionReason,
    pub node_id: String,
    /// Exact durable attempt awaiting operator action. Older v1 records may
    /// omit this and are resolved through a status-filtered compatibility
    /// lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

/// Durable provenance for a graph run created through the explicit candidate
/// validation surface. Ordinary discovery runs never carry this marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateTestRef {
    pub candidate_id: String,
    pub revision: u64,
    pub content_hash: String,
}

/// Durable provenance only. Dispatch additionally requires a live work lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkGraphOwner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_roles: Option<std::collections::BTreeMap<String, miumiu_core::tool::WorkToolRole>>,
    pub tools: std::collections::BTreeSet<String>,
    pub mode: miumiu_core::work::WorkOrchestration,
    pub binding: miumiu_core::WorkBinding,
    pub root_run_id: String,
    pub invocation_id: String,
    pub spec_revision: u64,
    pub control_revision: u64,
    pub environment_id: Option<String>,
    pub request_digest: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_owner: Option<WorkGraphOwner>,
    #[serde(default)]
    pub context: GraphContextState,
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub run_id: String,
    pub thread_id: String,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    /// Stable identity of the exact tool contracts used to plan, validate,
    /// and execute this run. Empty only for legacy generation-only records,
    /// which cannot be resumed automatically.
    #[serde(default)]
    pub tool_snapshot_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    /// Exact parent node attempt that created this run. New child runs always
    /// persist this alongside `parent_run_id` in their atomic creation batch;
    /// it is the authoritative causal link for effect recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<TemplateRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_test: Option<CandidateTestRef>,
    pub active_plan_revision: u32,
    pub status: GraphRunStatus,
    pub inputs: Value,
    pub state: Value,
    pub state_revision: u64,
    #[serde(default)]
    pub ready_node_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_node_id: Option<String>,
    pub next_event_seq: u64,
    pub replan_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<GraphSuspension>,
    pub started_at_ts: u64,
    pub updated_at_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NodeExecutionStatus {
    Ready,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Suspended,
    Interrupted,
    EffectUnknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpansionExecution {
    pub source_node_id: String,
    pub item_name: String,
    pub index: usize,
    pub total: usize,
    pub item: Value,
    pub attempt: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeExecution {
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub execution_id: String,
    pub run_id: String,
    pub plan_revision: u32,
    pub node_id: String,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expansion: Option<ExpansionExecution>,
    pub status: NodeExecutionStatus,
    pub effect_class: EffectClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_key: Option<String>,
    /// Durable child graph roots created by this exact node attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub child_run_ids: Vec<String>,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    pub input_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_hash: Option<String>,
    pub state_revision_read: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_revision_written: Option<u64>,
    pub started_at_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffectReceiptStatus {
    Prepared,
    Committed,
    Unknown,
    NotCommitted,
    PartiallyCommitted,
    Compensated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectReceipt {
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub effect_key: String,
    pub run_id: String,
    pub plan_revision: u32,
    pub node_id: String,
    pub effect_class: EffectClass,
    pub status: EffectReceiptStatus,
    pub request_hash: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_hash: Option<String>,
    pub prepared_at_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_at_ts: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunEventKind {
    RunCreated,
    PlanActivated,
    NodeReady,
    NodeStarted,
    NodeSucceeded,
    NodeFailed,
    NodeSkipped,
    NodeSuspended,
    EffectPrepared,
    EffectCommitted,
    EffectUnknown,
    EffectResolved,
    ConstraintsChanged,
    EvidenceConsidered,
    ReplanDiscarded,
    ReplanStarted,
    Replanned,
    ReplanFailed,
    RunSuspended,
    RunResumed,
    ApprovalResolved,
    RunCompleted,
    RunFailed,
    RunCancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub run_id: String,
    pub sequence: u64,
    pub plan_revision: u32,
    pub state_revision: u64,
    pub kind: RunEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_execution_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
    pub created_at_ts: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TemplateCandidateStatus {
    Draft,
    Validated,
    Rejected,
    Promoted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateValidationReport {
    pub validator: String,
    pub passed: bool,
    #[serde(default)]
    pub diagnostics: Vec<String>,
    #[serde(default)]
    pub tested_run_ids: Vec<String>,
    pub created_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateCandidate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_template: Option<TemplateRef>,
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub candidate_id: String,
    pub revision: u64,
    pub status: TemplateCandidateStatus,
    #[serde(default)]
    pub origin_run_ids: Vec<String>,
    pub proposed_graph: GraphDefinition,
    pub intent: String,
    pub input_schema: Value,
    pub state_schema: Value,
    pub output_schema: Value,
    #[serde(default)]
    pub tool_schema_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub validation_reports: Vec<TemplateValidationReport>,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowTemplateVersion {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_template: Option<TemplateRef>,
    #[serde(default)]
    pub validation_reports: Vec<TemplateValidationReport>,
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub template_id: String,
    pub version: u64,
    pub name: String,
    pub description: String,
    pub intent: String,
    pub input_schema: Value,
    pub state_schema: Value,
    pub output_schema: Value,
    pub graph: GraphDefinition,
    #[serde(default)]
    pub tool_schema_hashes: BTreeMap<String, String>,
    pub origin_candidate_id: String,
    #[serde(default)]
    pub origin_run_ids: Vec<String>,
    pub content_hash: String,
    pub created_at_ts: u64,
    pub published_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TemplateAlias {
    #[serde(default = "graph_schema_version")]
    pub schema_version: u32,
    pub template_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<u64>,
    #[serde(default)]
    pub disabled_versions: Vec<u64>,
    pub revision: u64,
    pub updated_at_ts: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_limits_defaults_are_bounded() {
        assert_eq!(
            GraphLimits::default(),
            GraphLimits {
                max_nodes: 128,
                max_fanout: 16,
                max_subgraph_depth: 4,
                max_replans: 2,
            }
        );
    }

    #[test]
    fn node_and_binding_records_use_camel_case_json() {
        let node = GraphNode {
            node_id: "agent".to_string(),
            kind: NodeKind::RestrictedAgent {
                prompt: "Return JSON".to_string(),
                allowed_tools: vec!["read".to_string()],
                output_schema: None,
            },
            effect_class: EffectClass::ReadOnly,
            input_bindings: vec![NodeInputBinding {
                target_pointer: "/request".to_string(),
                value: ValueBinding::NodeOutput {
                    node_id: "prepare".to_string(),
                    pointer: "/text".to_string(),
                },
            }],
            output_pointer: Some("/agent".to_string()),
            idempotency_key: None,
            retry_policy: RetryPolicy::default(),
            timeout_ms: Some(1_000),
            postcondition: None,
        };

        let value = serde_json::to_value(node).unwrap();
        assert_eq!(value["nodeId"], "agent");
        assert_eq!(value["kind"], "restrictedAgent");
        assert_eq!(value["effectClass"], "readOnly");
        assert_eq!(value["inputBindings"][0]["targetPointer"], "/request");
        assert_eq!(value["inputBindings"][0]["value"]["source"], "nodeOutput");
    }

    #[test]
    fn graph_definition_round_trips_default_limits() {
        let definition = GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "one".to_string(),
            entry_node_id: "start".to_string(),
            terminal_node_ids: vec!["start".to_string()],
            nodes: vec![GraphNode {
                node_id: "start".to_string(),
                kind: NodeKind::Guard {
                    predicate: Predicate::Truthy {
                        value: ValueBinding::Literal {
                            value: Value::Bool(true),
                        },
                    },
                },
                effect_class: EffectClass::Pure,
                input_bindings: Vec::new(),
                output_pointer: None,
                idempotency_key: None,
                retry_policy: RetryPolicy::default(),
                timeout_ms: None,
                postcondition: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        };

        let json = serde_json::to_string(&definition).unwrap();
        let decoded: GraphDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, definition);
    }
}

impl GraphRunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            GraphRunStatus::Completed
                | GraphRunStatus::Failed
                | GraphRunStatus::Cancelled
                | GraphRunStatus::EffectUnknown
        )
    }
}
