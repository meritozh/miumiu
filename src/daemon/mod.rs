pub mod client;
pub mod r#loop;
pub mod memory_wire;
pub mod protocol;
pub mod server;
pub mod service;
pub(crate) mod setup;
#[cfg(test)]
pub(crate) mod testing;

pub mod harness;
mod work;
pub mod work_wire;

/// Sealed proof that the authenticated root chat adapter received human input.
/// Internal agents and generic tool HTTP endpoints cannot construct it.
pub(crate) struct HumanMessageOrigin(());
