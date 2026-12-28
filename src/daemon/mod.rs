mod auth;
mod error;
mod settings;
mod workspace;
pub mod client;
mod desktop_layout;
pub mod harness;
pub mod r#loop;
mod memories;
mod purge;
pub mod protocol;
pub mod server;
pub mod service;
pub mod v2;
pub(crate) mod setup;
#[cfg(test)]
pub(crate) mod testing;

/// Sealed proof that the authenticated root chat adapter received human input.
/// Internal agents and generic tool HTTP endpoints cannot construct it.
pub(crate) struct HumanMessageOrigin(());

#[cfg(test)]
impl HumanMessageOrigin {
    pub(crate) fn for_test() -> Self {
        Self(())
    }
}
