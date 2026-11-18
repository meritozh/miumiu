//! Persistent work rules and transactions. The engine is the command/query
//! interface; state transitions and storage are private implementation details.
mod amendment;
mod coding_tools;
mod context;
mod contracts;
mod goal;
pub use goal::{
    GoalPlan, GoalPlanInput, GoalSchedule, GoalState, GoalTodo, MissedTrigger, PlanReview,
    SessionGoal,
};
mod environment;
mod environment_files;
pub(crate) mod graphs;
pub(crate) mod harness;
pub use environment::{CodingProject, EnvironmentRecord, EnvironmentStatus};
mod dialogue;
pub(crate) mod front_tools;
pub(crate) mod intake;
mod source_scope;
pub use amendment::{AttentionVersion, BudgetAmendment, SpecAmendment, TextAmendment};
pub(crate) mod driver;
mod runtime;
mod tools;
pub(crate) use context::WorkContext;
pub use context::{ContentKind, ContentRecord};
pub use runtime::{
    ResearchSpec, WorkCommandRequest, WorkCreateRequest, WorkOperationStatus, WorkRuntime,
    WorkUserAction,
};
mod engine;
pub(crate) mod execution;
mod inbox;
mod model;
mod presentation;
mod text;
pub use inbox::{
    NotificationKind, NotificationState, NotificationTarget, ReadNotifications,
    ReadNotificationsResult, WorkNotification, WorkNotifications, WorkStoreBinding, WorkSync,
};
pub use presentation::{
    WorkActionHint, WorkActionKind, WorkDetail, WorkExecutionDetail, WorkSummaries, WorkSummary,
    WorkText,
};
mod settlement;
mod store;
pub(crate) use store::{
    graph_format_fence, harness_dispatch_guard, harness_result_guard, validate_existing_storage,
};
mod transition;
mod usage;
pub use usage::WorkUsage;
pub(crate) use usage::{reserve_harness_usage, settle_harness_usage};

pub use contracts::*;
pub use engine::WorkEngine;
pub use model::{
    Acceptance, Attention, AttentionStatus, Completion, ControlFact, CycleOutcome, Delivery,
    InputStatus, WorkCycle, WorkEvent, WorkEventKind, WorkInput, WorkSpec, WorkView,
};

#[cfg(test)]
mod tests;
