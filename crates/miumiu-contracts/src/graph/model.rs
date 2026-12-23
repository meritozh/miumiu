
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use miumiu_core::EffectClass;

use crate::permission::CallSelection;

pub const GRAPH_SCHEMA_VERSION: u32 = 2;

fn graph_schema_version() -> u32 {
    GRAPH_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GraphLimits {
    pub max_nodes: usize,
    pub max_fanout: usize,
    pub max_replans: u32,
}

impl Default for GraphLimits {
    fn default() -> Self {
        Self {
            max_nodes: 128,
            max_fanout: 16,
            max_replans: 2,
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
    /// One agent call: the task, and how to run it. The instructions it runs
    /// under are not part of the node; whoever executes it supplies them.
    Agent {
        prompt: String,
        #[serde(default)]
        selection: CallSelection,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub initial_backoff_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_backoff_ms: Option<u64>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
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
}

/// Run-owned goal, references and recovery pointers, independent of a template.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GraphContextState {
    pub goal: String,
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
    pub records: Vec<mmdb::context::ContextRecord>,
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
    /// The round attempt that drives the graph: the one whose tool call
    /// created it, then the one whose call resumed it. Its agent nodes'
    /// calls run under it; a node's start records it, so after a restart
    /// the graph knows which attempt drove the node.
    pub round: RoundAttempt,
}

impl WorkGraphOwner {
    /// Whether `other` owns the same graph: the same Work, invocation and
    /// grant, whichever round attempt drives it now.
    pub fn same_graph(&self, other: &Self) -> bool {
        Self { round: other.round.clone(), ..self.clone() } == *other
    }
}

/// A round attempt as a Work graph's agent nodes depend on it: their calls
/// run under the attempt, within its mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RoundAttempt {
    pub attempt: crate::harness::AttemptKey,
    pub mode: crate::permission::EffectiveMode,
}

impl RoundAttempt {
    /// This record once the attempt `attempt` of a later round, at `mode`,
    /// drives the graph on: the graph's calls go under the new attempt, at
    /// no wider a mode than any round that drove the graph ran at.
    pub fn continued_by(&self, attempt: crate::harness::AttemptKey, mode: crate::permission::EffectiveMode) -> Self {
        let within = |a: &crate::permission::EffectiveMode, b: &crate::permission::EffectiveMode| {
            a.runtime <= b.runtime && a.interaction <= b.interaction
        };
        let mode = if within(&mode, &self.mode) {
            mode
        } else if within(&self.mode, &mode) {
            self.mode
        } else {
            // Each is narrower on one axis: the narrower of each, which no
            // attempt asked for or fell back to.
            crate::permission::EffectiveMode {
                runtime: mode.runtime.min(self.mode.runtime),
                interaction: mode.interaction.min(self.mode.interaction),
                requested: None,
                fallback: false,
            }
        };
        Self { attempt, mode }
    }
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
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<miumiu_core::TopicId>,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    /// Stable identity of the exact tool contracts used to plan, validate,
    /// and execute this run. Empty only for legacy generation-only records,
    /// which cannot be resumed automatically.
    #[serde(default)]
    pub tool_snapshot_digest: String,
    /// The parent graph run, for nested graphs. Never a chat or agent run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    /// The run whose conversation turn this graph's history records continue:
    /// the chat, agent-node or tool run that invoked the graph. Work graphs have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoking_run_id: Option<String>,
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
    Running,
    Succeeded,
    Failed,
    Suspended,
    Interrupted,
    EffectUnknown,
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
    pub status: NodeExecutionStatus,
    pub effect_class: EffectClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_key: Option<String>,
    pub input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    pub input_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_hash: Option<String>,
    pub started_at_ts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The agent call an agent node's execution makes, keyed by its
    /// execution id under its graph run; written as the execution starts,
    /// so the graph finds the call it made after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child: Option<crate::harness::ChildCall>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EffectReceiptStatus {
    Prepared,
    Committed,
    Unknown,
    NotCommitted,
    PartiallyCommitted,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A graph resumed in a later round goes under the new round's attempt,
    /// at the narrower of the two modes on each axis; the owner of the graph
    /// is the same whichever attempt drives it.
    #[test]
    fn a_resumed_work_graph_takes_the_new_attempt_at_the_narrower_mode() {
        use crate::harness::AttemptKey;
        use crate::permission::{EffectiveMode, InteractionMode::*, RuntimeMode::*};
        let key = |run: &str| AttemptKey { run_id: run.into(), attempt_id: format!("{run}-a"), fence: 1 };
        let mode = |runtime, interaction, requested| EffectiveMode { runtime, interaction, requested, fallback: false };
        let first = RoundAttempt { attempt: key("round-1"), mode: mode(FullAccess, Default, Some(FullAccess)) };

        let narrower = first.continued_by(key("round-2"), mode(ApprovalRequired, Default, Some(ApprovalRequired)));
        assert_eq!(narrower, RoundAttempt { attempt: key("round-2"), mode: mode(ApprovalRequired, Default, Some(ApprovalRequired)) });
        let wider = narrower.continued_by(key("round-3"), mode(FullAccess, Default, None));
        assert_eq!(wider, RoundAttempt { attempt: key("round-3"), mode: mode(ApprovalRequired, Default, Some(ApprovalRequired)) });
        let crossed = wider.continued_by(key("round-4"), mode(FullAccess, Plan, None));
        assert_eq!(crossed.mode, mode(ApprovalRequired, Plan, None));

        let owner = WorkGraphOwner {
            tool_roles: None, tools: std::collections::BTreeSet::new(), mode: miumiu_core::work::WorkOrchestration::Delegate,
            binding: miumiu_core::WorkBinding { work_id: miumiu_core::WorkId::new(), cycle_no: 1, assignment_id: miumiu_core::AssignmentId::new(), assignment_generation: 1 },
            root_run_id: "round-1".into(), invocation_id: "call".into(), spec_revision: 1, control_revision: 1,
            environment_id: None, request_digest: "d".into(), round: first,
        };
        let resumed = WorkGraphOwner { round: crossed, ..owner.clone() };
        assert!(owner.same_graph(&resumed) && resumed.same_graph(&owner) && owner != resumed);
        assert!(!owner.same_graph(&WorkGraphOwner { invocation_id: "another".into(), ..resumed }));
    }

    #[test]
    fn graph_definition_and_node_json_round_trip() {
        let definition = GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: "one".into(),
            entry_node_id: "agent".into(),
            terminal_node_ids: vec!["agent".into()],
            nodes: vec![GraphNode {
                node_id: "agent".into(),
                kind: NodeKind::RestrictedAgent {
                    prompt: "Return JSON".into(),
                    allowed_tools: vec!["read".into()],
                    output_schema: None,
                },
                effect_class: EffectClass::ReadOnly,
                input_bindings: vec![NodeInputBinding {
                    target_pointer: "/request".into(),
                    value: ValueBinding::NodeOutput {
                        node_id: "prepare".into(),
                        pointer: "/text".into(),
                    },
                }],
                output_pointer: Some("/agent".into()),
                idempotency_key: None,
                retry_policy: RetryPolicy::default(),
                timeout_ms: Some(1_000),
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        };
        let value = serde_json::to_value(&definition).unwrap();
        assert_eq!(value["nodes"][0]["kind"], "restrictedAgent");
        assert_eq!(value["nodes"][0]["effectClass"], "readOnly");
        assert_eq!(value["nodes"][0]["inputBindings"][0]["value"]["source"], "nodeOutput");
        assert_eq!(serde_json::from_value::<GraphDefinition>(value).unwrap(), definition);
    }

    /// An agent node is its task and its selection; a node that leaves the
    /// selection out takes the default, and the untyped legacy kind is gone.
    #[test]
    fn an_agent_node_is_its_task_and_selection() {
        let node: GraphNode = serde_json::from_value(serde_json::json!({
            "nodeId": "worker", "kind": "agent", "prompt": "summarize", "effectClass": "nonIdempotentWrite"
        }))
        .unwrap();
        assert_eq!(node.kind, NodeKind::Agent { prompt: "summarize".into(), selection: CallSelection::default() });
        let value = serde_json::to_value(&node).unwrap();
        assert_eq!((&value["kind"], &value["prompt"], &value["selection"]), (&serde_json::json!("agent"), &serde_json::json!("summarize"), &serde_json::json!({})));
        assert_eq!(serde_json::from_value::<GraphNode>(value).unwrap(), node);

        let planned: GraphNode = serde_json::from_value(serde_json::json!({
            "nodeId": "worker", "kind": "agent", "prompt": "summarize", "selection": {"interactionMode": "plan"}
        }))
        .unwrap();
        assert!(matches!(planned.kind, NodeKind::Agent { selection, .. } if selection.interaction_mode == Some(crate::permission::InteractionMode::Plan)));
        assert!(serde_json::from_value::<GraphNode>(serde_json::json!({
            "nodeId": "worker", "kind": "opaqueLegacy", "adapter": "agent", "config": {"prompt": "summarize"}
        }))
        .is_err());
    }
}

impl GraphRun {
    /// Whether the run stopped at an approval node and waits for an answer.
    pub fn awaits_approval(&self) -> bool {
        self.status == GraphRunStatus::Suspended
            && self.suspension.as_ref().is_some_and(|s| s.reason == GraphSuspensionReason::Approval)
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
