//! Shared prompt types rendered per turn.
use std::sync::Arc;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PromptTarget {
    System,
    Ephemeral,
}

#[derive(Debug, Clone)]
pub struct PromptRequest {
    pub session_id: String,
    /// The same session project snapshot used to bind the turn's tools.
    pub project: Option<crate::workspace::ProjectRecord>,
}

pub type PromptRenderer = Arc<dyn Fn(&PromptRequest) -> String + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSnapshot {
    pub system: String,
    pub ephemeral: Vec<String>,
}
