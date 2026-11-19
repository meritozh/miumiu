//! Scoped prompt contributions. A registration lives until its handle is dropped.
use miumiu_core::{FeatureId, FeatureScopeId, FeatureSnapshot};
use std::sync::Arc;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PromptTarget {
    System,
    Ephemeral,
}

#[derive(Debug, Clone)]
pub struct PromptRequest {
    pub session_id: String,
}

pub type PromptRenderer = Arc<dyn Fn(&PromptRequest) -> String + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSnapshot {
    pub system: String,
    pub ephemeral: Vec<String>,
}

pub struct PromptContribution {
    pub id: String,
    pub priority: i32,
    pub target: PromptTarget,
    pub feature: Option<FeatureId>,
    pub render: PromptRenderer,
}

pub trait Prompts: Send + Sync {
    fn contribute(
        &self,
        scope: FeatureScopeId,
        contribution: PromptContribution,
    ) -> anyhow::Result<Box<dyn Send + Sync>>;

    /// Applicable local contributions override globals with the same id.
    /// Order within each target is priority then id.
    fn render(
        &self,
        scope: FeatureScopeId,
        features: &FeatureSnapshot,
        request: &PromptRequest,
    ) -> PromptSnapshot;
}

pub const PROMPTS: nucleus_core::ServiceKey<dyn Prompts> =
    nucleus_core::ServiceKey::new("miumiu/prompts");
