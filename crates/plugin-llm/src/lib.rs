//! Shared wire and registry implementation. The host owns admission and agent execution.
pub mod adapter;
pub mod codex;
pub mod convert;
pub mod helpers;
pub mod registry;
pub use registry::RoutedModel;

pub use miumiu_contracts::model::ProviderModel;
