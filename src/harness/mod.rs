//! The daemon owns routing, attempt identity and settlement across all harnesses.
mod coordinator;
mod disclosure;
mod draft;
pub(crate) mod evidence;
mod handoff;
pub(crate) mod drivers;
pub mod inbox;
pub mod ledger;
pub(crate) mod native;
pub(crate) mod round;
mod routing;

pub use coordinator::AttemptCoordinator;
pub(crate) use coordinator::TurnRequest;
pub use routing::{Candidate, HarnessProfile, HarnessSelection, ModelBinding, RoutingDecision};

#[cfg(test)]
mod tests;
