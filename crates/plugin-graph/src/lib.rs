//! Graph feature plugin crate.
//!
//! Owns the durable workflow-graph runtime: [`engine::GraphEngine`] orchestration
//! (with the durable-safety invariants — feature/tool-snapshot digest pins,
//! effectUnknown handling, CAS checkpoint writes, incompatible-snapshot
//! validation), the [`store::GraphStore`] persistence, the [`planner`] LLM
//! planner, the [`model`] types, [`templates`] and [`validator`].
//!
//! `RuntimeGraphExecutor` (which bridges graph leaves to the root agent / rhai
//! workflow adapters) stays in the root crate for now; this crate only owns the
//! engine/store/planner core. The nucleus `GraphPlugin` wiring remains in root.
//!
//! Dependency boundary: depends on `miumiu-contracts` +
//! `miumiu-storage-contracts` + `plugin-store` + `plugin-llm` + `plugin-tools`
//! + `plugin-context` + `plugin-runs` + `nucleus-core` + `mmdb` + `serde` +
//! `tokio`.

pub mod binding;

pub mod engine;
pub mod executor;
pub mod graph_plugin;
pub mod model;
pub mod planner;
pub mod rhai_runtime;
pub mod runtime_executor;
pub mod store;
pub mod templates;
pub mod validator;
pub mod workflow_steps;

pub use engine::{EffectResolution, GraphEngine, GraphRecoveryReport, GraphRunRequest};
pub use executor::{GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput};
pub use graph_plugin::{GraphPlugin, GraphRuntimeServices, GRAPH_RUNTIME};
pub use model::{
    CandidateTestRef, GraphDefinition, GraphRun, GraphRunStatus, TemplateAlias, TemplateCandidate,
    WorkflowTemplateVersion,
};
pub use planner::{
    GraphPlanner, InitialPlanRequest, LlmGraphPlanner, PlannerObservation, ReplanRequest,
    ReplanResult, ToolContract,
};
pub use rhai_runtime::RhaiWorkflowEngine;
pub use runtime_executor::RuntimeGraphExecutor;
pub use store::GraphStore;
pub use templates::{
    CandidatePatch, DraftCandidateRequest, InputParameterization, PreparedCandidateTestRun,
    PromotionRequest, PromotionResult, TemplateManager, TemplateSelector,
};
pub use workflow_steps::{WorkflowStep, MAX_MEMORY_RECALL_LIMIT};
