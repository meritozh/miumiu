use serde::{Deserialize, Serialize};

use crate::{FeatureSnapshot, TopicId, WorkBinding};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Chat,
    Subagent,
    Task,
    Work,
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
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<TopicId>,
    pub parent_run_id: Option<String>,
    pub step_id: u64,
    pub profile_id: String,
    pub profile_revision: u64,
    pub feature_digest: String,
    pub attempt: u32,
    pub kind: RunKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<WorkBinding>,
}

impl RunContext {
    fn build(
        run_id: String,
        session_id: String,
        topic_id: Option<TopicId>,
        parent_run_id: Option<String>,
        kind: RunKind,
        features: &FeatureSnapshot,
        work: Option<WorkBinding>,
    ) -> Self {
        Self {
            run_id,
            session_id,
            topic_id,
            parent_run_id,
            step_id: 0,
            profile_id: features.profile_id.clone(),
            profile_revision: features.profile_revision,
            feature_digest: features.digest.clone(),
            attempt: 1,
            kind,
            work,
        }
    }

    pub fn root(session_id: impl Into<String>, kind: RunKind, features: &FeatureSnapshot) -> Self {
        Self::build(
            uuid::Uuid::new_v4().to_string(),
            session_id.into(),
            None,
            None,
            kind,
            features,
            None,
        )
    }

    pub fn chat(session_id: impl Into<String>, features: &FeatureSnapshot) -> Self {
        Self::root(session_id, RunKind::Chat, features)
    }

    pub fn external(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        features: &FeatureSnapshot,
    ) -> Self {
        Self::build(
            run_id.into(),
            session_id.into(),
            None,
            None,
            RunKind::Task,
            features,
            None,
        )
    }

    pub fn child(&self, kind: RunKind, features: &FeatureSnapshot) -> Self {
        Self::build(
            uuid::Uuid::new_v4().to_string(),
            self.session_id.clone(),
            self.topic_id,
            Some(self.run_id.clone()),
            kind,
            features,
            self.work,
        )
    }

    /// The run `run_id` of an agent call this run makes in the call's own
    /// session: a subagent run under this one, on no topic and outside any
    /// Work.
    pub fn in_child_session(
        &self,
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        features: &FeatureSnapshot,
    ) -> Self {
        Self::build(
            run_id.into(),
            session_id.into(),
            None,
            Some(self.run_id.clone()),
            RunKind::Subagent,
            features,
            None,
        )
    }

    pub fn with_topic(&self, topic_id: Option<TopicId>) -> Self {
        let mut context = self.clone();
        context.topic_id = topic_id;
        context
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
        let topic_id = TopicId::new();
        let parent = RunContext::chat("session-1", &parent_features).with_topic(Some(topic_id));
        let child = parent.child(RunKind::Subagent, &child_features);

        assert_eq!(child.parent_run_id.as_deref(), Some(parent.run_id.as_str()));
        assert_eq!(child.session_id, parent.session_id);
        assert_eq!(child.topic_id, Some(topic_id));
        assert_eq!(child.profile_id, "child");
        assert_eq!(child.feature_digest, child_features.digest);
    }

    /// The kinds a run can be, as they are persisted; the workflow and
    /// memory kinds nothing produced are gone.
    #[test]
    fn run_kinds_keep_their_persisted_names() {
        let kinds = [RunKind::Chat, RunKind::Subagent, RunKind::Task, RunKind::Work];
        assert_eq!(serde_json::to_value(kinds).unwrap(), serde_json::json!(["chat", "subagent", "task", "work"]));
        for gone in ["workflow", "memory"] {
            assert!(serde_json::from_value::<RunKind>(serde_json::json!(gone)).is_err(), "{gone}");
        }
    }
}
