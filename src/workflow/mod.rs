//! Workflow feature implementation — extracted to `plugin-feature-workflow`
//! (Phase 6c).
//!
//! Re-exported here so existing `crate::workflow::*` paths keep working. The
//! submodules are preserved as shims because root references
//! `crate::workflow::rhai_runtime::RhaiWorkflowEngine` and
//! `crate::workflow::event_sources::{EventBus, auto_discover_timers}` by their
//! module paths. The nucleus `WorkflowFeaturePlugin` wiring, service-key glue,
//! and runtime recovery orchestration stay in the root crate (Phase 7).

pub mod compile;
pub mod event_sources;
pub mod rhai_runtime;

pub use plugin_feature_workflow::*;
