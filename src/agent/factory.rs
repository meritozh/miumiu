use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::agent::core::Agent;
use crate::agent::prompt::{PromptRequest, PromptRuntime};
use crate::agent::types::{AgentConfig, AgentRunBudget};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::llm::router::LlmRouter;
use crate::tools::registry::ToolRegistry;

/// Creates isolated agents against one immutable feature profile.
pub struct AgentFactory {
    router: Arc<LlmRouter>,
    tools: Arc<ToolRegistry>,
    prompts: Arc<PromptRuntime>,
    default_features: Arc<FeatureSnapshot>,
    run_budget: AgentRunBudget,
    next_scope: AtomicU64,
}

impl AgentFactory {
    pub fn new(
        router: Arc<LlmRouter>,
        tools: Arc<ToolRegistry>,
        prompts: Arc<PromptRuntime>,
        default_features: Arc<FeatureSnapshot>,
        run_budget: AgentRunBudget,
    ) -> Self {
        Self {
            router,
            tools,
            prompts,
            default_features,
            run_budget,
            next_scope: AtomicU64::new(1),
        }
    }

    pub fn build(&self, session_id: &str) -> Agent {
        self.build_with_profile(session_id, self.default_features.clone())
    }

    pub fn build_with_profile(
        &self,
        session_id: &str,
        feature_snapshot: Arc<FeatureSnapshot>,
    ) -> Agent {
        let feature_scope = FeatureScopeId::new(self.next_scope.fetch_add(1, Ordering::Relaxed));
        let prompt = self.prompts.render(
            feature_scope,
            &feature_snapshot,
            &PromptRequest {
                session_id: session_id.to_string(),
            },
        );
        Agent::new(
            self.router.clone(),
            self.tools.clone(),
            AgentConfig {
                system_prompt: prompt.system,
                run_budget: self.run_budget.clone(),
                feature_scope,
                feature_snapshot,
                ..Default::default()
            },
        )
    }

    pub fn default_features(&self) -> &Arc<FeatureSnapshot> {
        &self.default_features
    }

    pub fn prompts(&self) -> &Arc<PromptRuntime> {
        &self.prompts
    }
}
