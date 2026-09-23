//! Re-exports for the extracted `plugin-tasks` crate.
//!
//! The concrete `TaskBroker` / `TaskHandle` / `TaskKind` / `TaskStatus` /
//! `TaskInfo` / `TaskEvent` types and the `TaskRuntimePlugin` now live in
//! `crates/plugin-tasks`. This module keeps the historical
//! `crate::runtime::task_broker::*` path working so call sites across the
//! root package do not have to be touched in this phase.

pub use plugin_tasks::{
    TaskBroker, TaskEvent, TaskHandle, TaskInfo, TaskKind, TaskRuntimePlugin, TaskStatus, TASKS,
};
