//! Persistent work rules and transactions. The engine is the command/query
//! interface; state transitions and storage are private implementation details.
#[cfg(feature = "feature-work")]
mod amendment;
#[cfg(feature = "feature-work")]
mod coding_tools;
#[cfg(feature = "feature-work")]
mod context;
mod contracts;
#[cfg(feature = "feature-work")]
mod goal;
pub use miumiu_contracts::work::{
    GoalPlan, GoalSchedule, MissedTrigger, ResearchSpec, WorkCommandRequest, WorkCreateRequest,
};
pub use model::{PlanReview, GoalState, GoalTodo, SessionGoal};
#[cfg(feature = "feature-work")]
mod environment;
#[cfg(feature = "feature-work")]
pub(crate) mod graphs;
#[cfg(feature = "feature-work")]
pub(crate) mod harness;
#[cfg(feature = "feature-work")]
pub use environment::{CodingProject, EnvironmentRecord, EnvironmentStatus};
#[cfg(feature = "feature-work")]
pub(crate) mod front_tools;
#[cfg(feature = "feature-work")]
pub(crate) mod intake;
#[cfg(feature = "feature-work")]
pub use amendment::{AttentionVersion, BudgetAmendment, SpecAmendment, TextAmendment};
#[cfg(feature = "feature-work")]
pub(crate) mod driver;
#[cfg(feature = "feature-work")]
mod runtime;
#[cfg(feature = "feature-work")]
mod tools;
pub use model::{ContentKind, ContentRecord};
#[cfg(feature = "feature-work")]
pub use runtime::WorkRuntime;
#[cfg(feature = "feature-work")]
mod engine;
#[cfg(feature = "feature-work")]
pub(crate) mod execution;
mod model;
mod store;
pub(crate) use store::validate_existing_storage;
#[cfg(feature = "feature-work")]
pub(crate) use store::{harness_dispatch_guard, harness_result_guard};
#[cfg(feature = "feature-work")]
mod transition;
#[cfg(feature = "feature-work")]
mod usage;
pub use model::WorkUsage;
#[cfg(feature = "feature-work")]
pub(crate) use usage::{reserve_harness_usage, settle_harness_usage};

pub use contracts::*;
pub use model::{
    Acceptance, Attention, AttentionStatus, Completion, ControlFact, CycleOutcome, Delivery,
    InputStatus, WorkCycle, WorkEvent, WorkEventKind, WorkInput, WorkSpec, WorkView,
};

#[cfg(all(test, feature = "feature-work"))]
mod tests;
