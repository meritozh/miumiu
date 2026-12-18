//! Persistent work rules and transactions. The engine is the command/query
//! interface; state transitions and storage are private implementation details.
#[cfg(feature = "feature-work")]
mod coding_tools;
#[cfg(feature = "feature-work")]
mod context;
#[cfg(feature = "feature-work")]
mod goal;
pub use miumiu_contracts::work::{
    GoalPlan, GoalSchedule, MissedTrigger, ResearchSpec, WorkCommandRequest, WorkCreateRequest,
};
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
pub use runtime::{AttentionVersion, BudgetAmendment, SpecAmendment, TextAmendment, WorkRuntime};
#[cfg(feature = "feature-work")]
pub(crate) mod driver;
#[cfg(feature = "feature-work")]
mod runtime;
#[cfg(feature = "feature-work")]
mod rounds;
#[cfg(feature = "feature-work")]
mod tools;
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
#[cfg(feature = "feature-work")]
pub(crate) use usage::{reserve_harness_usage, settle_harness_usage};

pub use model::*;

#[cfg(all(test, feature = "feature-work"))]
mod tests;
