use serde::{Deserialize, Serialize};

use crate::FeatureSnapshot;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Chat,
    Subagent,
    Workflow,
    Memory,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    Prepare,
    AgentLoop,
    Commit,
    PostProcess,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunContext {
    pub run_id: String,
    pub thread_id: String,
    pub parent_run_id: Option<String>,
    pub step_id: u64,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    pub attempt: u32,
    pub kind: RunKind,
}

impl RunContext {
    pub fn root(thread_id: impl Into<String>, kind: RunKind, features: &FeatureSnapshot) -> Self {
        Self {
            // A fresh random UUID on every root run. There is deliberately no
            // test seam on this path: a static run_id forced via environment
            // would let one test's id collide with every other run's receipts,
            // telemetry and persisted state. Tests that need a deterministic
            // identity construct the context explicitly (`RunContext::external`
            // or `RunContext::child`) rather than flipping a global switch.
            run_id: uuid::Uuid::new_v4().to_string(),
            thread_id: thread_id.into(),
            parent_run_id: None,
            step_id: 0,
            profile_id: features.profile_id.clone(),
            profile_revision: features.profile_revision,
            feature_digest: features.digest.clone(),
            attempt: 1,
            kind,
        }
    }

    pub fn chat(thread_id: impl Into<String>, features: &FeatureSnapshot) -> Self {
        Self::root(thread_id, RunKind::Chat, features)
    }

    pub fn external(
        thread_id: impl Into<String>,
        run_id: impl Into<String>,
        features: &FeatureSnapshot,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            thread_id: thread_id.into(),
            parent_run_id: None,
            step_id: 0,
            profile_id: features.profile_id.clone(),
            profile_revision: features.profile_revision,
            feature_digest: features.digest.clone(),
            attempt: 1,
            kind: RunKind::Task,
        }
    }

    pub fn child(&self, kind: RunKind, features: &FeatureSnapshot) -> Self {
        Self {
            run_id: uuid::Uuid::new_v4().to_string(),
            thread_id: self.thread_id.clone(),
            parent_run_id: Some(self.run_id.clone()),
            step_id: 0,
            profile_id: features.profile_id.clone(),
            profile_revision: features.profile_revision,
            feature_digest: features.digest.clone(),
            attempt: 1,
            kind,
        }
    }

    pub fn with_step(&self, step_id: u64) -> Self {
        let mut context = self.clone();
        context.step_id = step_id;
        context
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FeatureSnapshot;

    #[test]
    fn child_run_carries_an_attenuated_feature_identity() {
        let parent_features = FeatureSnapshot::default();
        let child_features = parent_features.attenuate("child", &[]).unwrap();
        let parent = RunContext::chat("thread", &parent_features);
        let child = parent.child(RunKind::Subagent, &child_features);

        assert_eq!(child.parent_run_id.as_deref(), Some(parent.run_id.as_str()));
        assert_eq!(child.thread_id, parent.thread_id);
        assert_eq!(child.profile_id, "child");
        assert_eq!(child.feature_digest, child_features.digest);
    }
}
