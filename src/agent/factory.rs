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
    workspace_policy: Arc<crate::tools::sandbox::Sandbox>,
}

impl AgentFactory {
    pub fn new(
        router: Arc<LlmRouter>,
        tools: Arc<ToolRegistry>,
        prompts: Arc<PromptRuntime>,
        default_features: Arc<FeatureSnapshot>,
        run_budget: AgentRunBudget,
        workspace_policy: Arc<crate::tools::sandbox::Sandbox>,
    ) -> Self {
        Self {
            router,
            tools,
            prompts,
            default_features,
            run_budget,
            workspace_policy,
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
        self.build_bound(
            session_id,
            self.tools.allocate_scope(),
            feature_snapshot,
            None,
            self.run_budget.clone(),
        )
    }

    /// An agent for an agent call's child session: `features`, under the
    /// call's `instructions` in place of the configured system prompt, its
    /// run budget the configured one within `cap`, what its parent has left.
    /// A call one of a Work graph's nodes makes runs under `lease`, the
    /// graph's lease re-identified for the call: its tools and model calls
    /// are the Work's, and the Work's authority keeps its budget, so only
    /// `cap` bounds it beyond that.
    pub(crate) fn build_child(
        &self,
        session_id: &str,
        features: Arc<FeatureSnapshot>,
        instructions: String,
        cap: &AgentRunBudget,
        lease: Option<crate::runtime::execution::ExecutionHandle>,
    ) -> Agent {
        let (scope, budget) = match &lease {
            Some(lease) => (lease.scope(), cap.clone()),
            None => (self.tools.allocate_scope(), self.run_budget.within(cap)),
        };
        let mut agent = self.build_bound(session_id, scope, features, lease, budget);
        agent.set_system_prompt(instructions);
        agent
    }

    pub(crate) fn build_for_execution(
        &self,
        session_id: &str,
        scope: &crate::runtime::execution::ExecutionScope,
    ) -> Agent {
        let handle = scope.handle();
        // The round's lease keeps its budget.
        let mut agent = self.build_bound(
            session_id,
            handle.scope(),
            handle.features().clone(),
            Some(handle),
            AgentRunBudget::default(),
        );
        if let Some(prompt) = scope.prompt() {
            agent.set_system_prompt(prompt);
        }
        agent
    }

    fn build_bound(
        &self,
        session_id: &str,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
        execution: Option<crate::runtime::execution::ExecutionHandle>,
        run_budget: AgentRunBudget,
    ) -> Agent {
        let prompt = self.prompts.render(
            &feature_snapshot,
            &PromptRequest {
                session_id: session_id.to_string(),
                topic_id: None,
            },
        );
        Agent::new(
            self.router.clone(),
            self.tools.clone(),
            AgentConfig {
                system_prompt: prompt.system,
                run_budget,
                feature_scope,
                feature_snapshot,
                execution,
                workspace_policy: Some(self.workspace_policy.clone()),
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
