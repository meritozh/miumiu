//! Shared wire and registry implementation. The host owns admission and agent execution.
pub mod adapter;
pub mod codex;
pub mod convert;
pub mod helpers;
pub mod registry;
pub use registry::RoutedModel;

use miumiu_contracts::llm::ProviderId;
use rig_core::completion::CompletionModel;

/// A compiled transport builds its authenticated model. Both one-shot calls
/// and Work-authorized turns use this exact model and credential policy.
pub trait ProviderModel: Send + Sync + 'static {
    type Model: CompletionModel + 'static;
    const ID: ProviderId;
    fn model(&self, route: &RoutedModel<'_>, key: &str) -> anyhow::Result<Self::Model>;
}
