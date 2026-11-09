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
    pub active_model: Option<String>,
    pub activity: Arc<Vec<String>>,
    pub submission: Option<SubmissionState>,
    pub error: Option<String>,
    pub rejected_message: Option<String>,
}
impl ChatSnapshot {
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
