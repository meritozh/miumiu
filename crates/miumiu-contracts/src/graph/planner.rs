use super::{model::*, GraphValidationErrors};
use async_trait::async_trait;
use miumiu_core::FeatureId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolContract {
    pub name: String,
    pub feature: FeatureId,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_hash: Option<String>,
    pub effect_class: EffectClass,
    #[serde(default)]
    pub supports_idempotency: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannerObservation {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub message: String,
    #[serde(default)]
    pub data: Value,
}

#[derive(Debug, Clone)]
pub struct InitialPlanRequest {
    pub run: Option<miumiu_core::RunContext>,
    pub context: PlannerContext,
    pub goal: String,
    pub inputs: Value,
    pub available_tools: Vec<ToolContract>,
}

#[derive(Debug, Clone)]
pub struct ReplanRequest {
    pub run: Option<miumiu_core::RunContext>,
    pub context: PlannerContext,
    pub cause: ReplanCause,
    pub completed_executions: Vec<NodeExecution>,
    pub current_plan: PlanRevision,
    pub failed_execution: Option<NodeExecution>,
    pub observations: Vec<PlannerObservation>,
    pub available_tools: Vec<ToolContract>,
    /// Original run inputs are executor-only context used to identify values
    /// that must be redacted before any replanning prompt crosses the LLM
    /// trust boundary.
    pub source_inputs: Value,
    /// Number of replans already activated for this run.
    pub replan_count: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplanResult {
    pub graph: GraphDefinition,
    pub explanation: String,
}

#[derive(Debug, Clone, Copy)]
pub struct PlannerPolicy {
    pub graph_limits: GraphLimits,
    pub max_goal_bytes: usize,
    pub max_inputs_bytes: usize,
    pub max_tool_contracts: usize,
    pub max_tool_contract_bytes: usize,
    pub max_observations: usize,
    pub max_observation_bytes: usize,
    pub max_failed_execution_bytes: usize,
    pub max_prompt_bytes: usize,
    pub max_response_bytes: usize,
    pub max_explanation_bytes: usize,
    pub max_output_tokens: u32,
}

impl Default for PlannerPolicy {
    fn default() -> Self {
        Self {
            graph_limits: GraphLimits::default(),
            max_goal_bytes: 32 * 1024,
            max_inputs_bytes: 64 * 1024,
            max_tool_contracts: 128,
            max_tool_contract_bytes: 128 * 1024,
            max_observations: 32,
            max_observation_bytes: 64 * 1024,
            max_failed_execution_bytes: 64 * 1024,
            max_prompt_bytes: 256 * 1024,
            max_response_bytes: 256 * 1024,
            max_explanation_bytes: 16 * 1024,
            max_output_tokens: 16_384,
        }
    }
}

#[derive(Debug, Error)]
pub enum GraphPlannerError {
    #[error("invalid planner request: {0}")]
    InvalidRequest(String),
    #[error("planner limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("planner LLM request failed: {0}")]
    Llm(#[source] anyhow::Error),
    #[error("planner returned no JSON content")]
    EmptyResponse,
    #[error("planner attempted to call tools")]
    UnexpectedToolCall,
    #[error("planner response was truncated at the model output limit")]
    TruncatedResponse,
    #[error("planner response was not strict JSON: {0}")]
    InvalidJson(String),
    #[error("planner generated an invalid graph: {0}")]
    InvalidGraph(#[source] GraphValidationErrors),
    #[error("planner generated an incompatible graph: {0}")]
    IncompatibleGraph(String),
    #[error("no static replan result was configured")]
    NoStaticReplan,
}

#[async_trait]
pub trait GraphPlanner: Send + Sync {
    async fn plan(&self, request: InitialPlanRequest)
        -> Result<GraphDefinition, GraphPlannerError>;

    async fn replan(&self, request: ReplanRequest) -> Result<ReplanResult, GraphPlannerError>;

    /// New evidence need not change a valid plan. Implementations may keep the
    /// current frontier without spending a replan revision or budget.
    async fn consider_update(
        &self,
        _request: ReplanRequest,
    ) -> Result<Option<ReplanResult>, GraphPlannerError> {
        Ok(None)
    }
}
