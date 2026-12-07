mod binding;

pub const MAX_NODE_INPUT_BYTES: usize = 256 * 1024;

pub use miumiu_contracts::graph::{executor, model};

pub mod engine;
pub mod frontier;
pub mod journal;
pub mod planner;
pub mod runtime_executor;
pub mod store;
pub mod templates;
pub mod validator;

pub use engine::{EffectResolution, GraphEngine, GraphRecoveryReport, GraphRunRequest};
pub use executor::{GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput};
pub use model::{
    CandidateTestRef, GraphDefinition, GraphRun, GraphRunStatus, TemplateAlias, TemplateCandidate,
    WorkflowTemplateVersion,
};
pub use planner::{
    GraphPlanner, InitialPlanRequest, LlmGraphPlanner, PlannerObservation, ReplanRequest,
    ReplanResult, ToolContract,
};
pub use runtime_executor::RuntimeGraphExecutor;
pub use store::GraphStore;
pub use templates::{
    CandidatePatch, DraftCandidateRequest, InputParameterization, PreparedCandidateTestRun,
    PromotionRequest, PromotionResult, TemplateManager, TemplateSelector,
};
