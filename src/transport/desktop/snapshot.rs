//! Immutable remote state. Drafts, focus and presentation preferences belong to
//! the window Entity and are deliberately absent from this snapshot.
use crate::{
    daemon::protocol::{ModelSummary, ProviderSummary},
    runtime::{conversation::ConversationTurnRecord, store::ChatSessionSummary},
    skills::SkillPackage,
    transport::timeline::{build_timeline, TimelineBlock},
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(crate) struct SubmissionState {
    pub message_id: String,
    pub draft_revision: u64,
    pub canonical: String,
    pub accepted: bool,
    pub retryable: bool,
    pub running: bool,
    pub error: Option<String>,
}
#[derive(Clone, Default, Debug)]
pub(crate) enum PanelData {
    #[default]
    Unloaded,
    Loading(u64),
    Ready(Arc<Vec<String>>),
    Failed(String),
}
impl PanelData {
    pub fn complete(&mut self, request: u64, result: Result<Vec<String>, String>) {
        if matches!(self, Self::Loading(active) if *active == request) {
            *self = match result {
                Ok(rows) => Self::Ready(Arc::new(rows)),
                Err(error) => Self::Failed(error),
            };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelQuery {
    Working,
    History,
    Memory,
}
#[derive(Clone, Default)]
pub(crate) struct ChatSnapshot {
    pub revision: u64,
    pub generation: u64,
    pub session_id: String,
    pub connected: bool,
    pub conversation: Arc<Vec<ConversationTurnRecord>>,
    pub blocks: Arc<Vec<TimelineBlock>>,
    pub sessions: Arc<Vec<ChatSessionSummary>>,
    pub tasks: Arc<Vec<crate::runtime::task_broker::TaskInfo>>,
    pub sub_agents: Arc<Vec<crate::agent::subagent::SubAgentInfo>>,
    pub providers: Arc<Vec<ProviderSummary>>,
    pub models: Arc<Vec<ModelSummary>>,
    pub skills: Arc<Vec<SkillPackage>>,
    pub tools: Arc<Vec<String>>,
    pub working_context: PanelData,
    pub context_history: PanelData,
    pub memory: PanelData,
    pub memory_query: String,
    pub usage: Option<crate::agent::types::TokenUsage>,
    pub active_model: Option<String>,
    pub harness: crate::daemon::harness::SessionHarnessView,
    pub harness_feedback: Option<Arc<str>>,
    pub activity: Arc<Vec<String>>,
    pub submission: Option<SubmissionState>,
    pub error: Option<String>,
    pub rejected_message: Option<String>,
}
impl ChatSnapshot {
    pub fn panel_data_mut(&mut self, query: PanelQuery) -> &mut PanelData {
        match query {
            PanelQuery::Working => &mut self.working_context,
            PanelQuery::History => &mut self.context_history,
            PanelQuery::Memory => &mut self.memory,
        }
    }
    pub fn pending(&self) -> bool {
        self.submission.as_ref().is_some_and(|s| s.running)
            || self
                .conversation
                .iter()
                .any(|t| t.status == crate::runtime::conversation::ConversationStatus::Running)
    }
    pub fn rebuild(&mut self) {
        self.blocks = Arc::new(build_timeline(&self.conversation));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn superseded_response_cannot_replace_a_repeated_query_or_its_error() {
        let mut data = PanelData::Loading(3);
        data.complete(1, Ok(vec!["stale A".into()]));
        data.complete(2, Err("failed B".into()));
        assert!(matches!(data, PanelData::Loading(3)));
        data.complete(3, Err("failed current A".into()));
        data.complete(1, Ok(vec!["late A".into()]));
        assert!(matches!(data, PanelData::Failed(ref error) if error == "failed current A"));
    }
}
