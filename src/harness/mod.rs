//! The daemon owns routing, attempt identity and settlement across all harnesses.
mod adviser;
mod coordinator;
pub(crate) mod delegate;
mod disclosure;
mod draft;
mod evidence;
pub(crate) mod git_tools;
mod handoff;
pub use delegate::DelegateGrant;
mod driver;
pub(crate) mod drivers;
pub mod inbox;
pub mod ledger;
pub(crate) mod native;
mod profiles;
mod routing;
pub use profiles::{HarnessProfile, ModelBinding};
mod recovery;
mod transfer;

pub use coordinator::AttemptCoordinator;
pub(crate) use coordinator::TurnRequest;
pub use routing::{Candidate, HarnessSelection, RoutingDecision};
