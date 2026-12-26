//! The daemon owns routing, attempt identity and settlement across all harnesses.
mod builtin;
mod coordinator;
mod disclosure;
mod draft;
mod driver;
pub(crate) mod evidence;
mod handoff;
pub(crate) mod drivers;
pub mod inbox;
pub mod ledger;
pub(crate) mod native;
pub(crate) mod permission;
mod projection_retry;
pub(crate) mod round;
mod routing;

pub(crate) use builtin::BuiltinDriver;
pub use coordinator::AttemptCoordinator;
pub(crate) use projection_retry::{HeldProjection, StoppedWaiting};
pub(crate) use driver::{Drivers, HarnessDriver};
#[cfg(test)]
pub(crate) use drivers::{AcpDriver, AgentProcess, ClaudeSdkDriver, CodexDriver};
pub(crate) use coordinator::{TurnParent, TurnRequest};
pub use routing::{Candidate, HarnessProfile, HarnessSelection, ModelBinding, RoutingDecision};

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;
