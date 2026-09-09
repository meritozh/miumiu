use std::sync::Arc;
use std::time::Instant;

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::runtime::conversation::ConversationTurnRecord;
use crate::runtime::task_broker::{TaskInfo, TaskStatus};
use crate::transport::tui::slash::SlashEntry;
use crate::transport::tui::state::{
    ChatTuiApp, DetailOverlay, ProviderSummary, SessionPickerEntry, SkillEntry,
};
use crate::transport::tui::timeline::{build_timeline, TimelineBlock};

#[derive(Clone)]
pub(crate) struct ChatSnapshot {
    pub revision: u64,
    pub input_revision: u64,
    pub composer_text: String,
    pub conversation: Arc<Vec<ConversationTurnRecord>>,
    pub blocks: Arc<Vec<TimelineBlock>>,
    pub activity: Arc<Vec<String>>,
    pub tasks: Arc<Vec<TaskInfo>>,
    pub sub_agents: Arc<Vec<SubAgentInfo>>,
    pub providers: Arc<Vec<ProviderSummary>>,
    pub session_id: String,
    pub session_entries: Arc<Vec<SessionPickerEntry>>,
    pub session_matches: Arc<Vec<SessionPickerEntry>>,
    pub session_picker_open: bool,
    pub session_picker_query: String,
    pub session_picker_selected: usize,
    pub panel_visible: bool,
    pub thinking_visible: bool,
    pub all_operational_expanded: bool,
    pub pending: bool,
    pub should_quit: bool,
    pub selected_block: Option<String>,
    pub expansion_overrides: Arc<std::collections::HashMap<String, bool>>,
    pub slash_matches: Arc<Vec<SlashEntry>>,
    pub slash_selected: usize,
    pub slash_visible: bool,
    pub file_matches: Arc<Vec<String>>,
    pub file_selected: usize,
    pub file_visible: bool,
    pub detail: Option<DetailOverlay>,
    pub active_skill: Option<String>,
    pub active_agent: Option<String>,
    pub active_model: Option<String>,
    pub skills: Arc<Vec<SkillEntry>>,
    pub quit_armed: bool,
    pub clear_armed: bool,
    pub work_summary: Option<String>,
    pub boot_error: Option<String>,
}

impl ChatSnapshot {
    pub fn from_app(app: &ChatTuiApp, revision: u64, input_revision: u64) -> Self {
        let now = Instant::now();
        let blocks = build_timeline(&app.conversation);
        Self {
            revision,
            input_revision,
            composer_text: app.input.clone(),
            conversation: Arc::new(app.conversation.clone()),
            blocks: Arc::new(blocks),
            activity: Arc::new(app.activity.clone()),
            tasks: Arc::new(app.tasks.clone()),
            sub_agents: Arc::new(app.sub_agents.clone()),
            providers: Arc::new(app.providers.clone()),
            session_id: app.active_session.session_id().to_string(),
            session_entries: Arc::new(app.session_picker_entries.clone()),
            session_matches: Arc::new(app.session_picker_matches.clone()),
            session_picker_open: app.session_picker_open,
            session_picker_query: app.session_picker_query.clone(),
            session_picker_selected: app.session_picker_selected,
            panel_visible: app.panel_visible,
            thinking_visible: app.thinking_visible,
            all_operational_expanded: app.all_operational_expanded,
            pending: app.pending,
            should_quit: app.should_quit,
            selected_block: app.selected_block.clone(),
            expansion_overrides: Arc::new(app.expansion_overrides.clone()),
            slash_matches: Arc::new(app.slash_matches.clone()),
            slash_selected: app.slash_selected,
            slash_visible: app.slash_popup_visible(),
            file_matches: Arc::new(app.file_matches.clone()),
            file_selected: app.file_selected,
            file_visible: app.file_popup_visible(),
            detail: app.detail_overlay.clone(),
            active_skill: app.active_skill.clone(),
            active_agent: app.active_agent.clone(),
            active_model: app.active_chat_model(),
            skills: Arc::new(app.skills.clone()),
            quit_armed: app.quit_armed_until.is_some_and(|deadline| deadline >= now),
            clear_armed: app
                .clear_armed_until
                .is_some_and(|deadline| deadline >= now),
            work_summary: work_summary(&app.tasks, &app.sub_agents),
            boot_error: None,
        }
    }

    pub fn boot_error(message: String) -> Self {
        Self {
            revision: 0,
            input_revision: 0,
            composer_text: String::new(),
            conversation: Arc::new(Vec::new()),
            blocks: Arc::new(Vec::new()),
            activity: Arc::new(Vec::new()),
            tasks: Arc::new(Vec::new()),
            sub_agents: Arc::new(Vec::new()),
            providers: Arc::new(Vec::new()),
            session_id: String::new(),
            session_entries: Arc::new(Vec::new()),
            session_matches: Arc::new(Vec::new()),
            session_picker_open: false,
            session_picker_query: String::new(),
            session_picker_selected: 0,
            panel_visible: false,
            thinking_visible: false,
            all_operational_expanded: false,
            pending: false,
            should_quit: false,
            selected_block: None,
            expansion_overrides: Arc::new(std::collections::HashMap::new()),
            slash_matches: Arc::new(Vec::new()),
            slash_selected: 0,
            slash_visible: false,
            file_matches: Arc::new(Vec::new()),
            file_selected: 0,
            file_visible: false,
            detail: None,
            active_skill: None,
            active_agent: None,
            active_model: None,
            skills: Arc::new(Vec::new()),
            quit_armed: false,
            clear_armed: false,
            work_summary: None,
            boot_error: Some(message),
        }
    }

    pub fn action_hint(&self) -> &'static str {
        if self.quit_armed {
            "Enter confirm quit  ·  any other key cancels"
        } else if self.clear_armed {
            "Enter confirm clear  ·  any other key cancels"
        } else if self.session_picker_open {
            "↑↓ choose  Enter open  Esc close"
        } else if self.detail.is_some() {
            "↑↓ scroll  Esc close"
        } else if self.slash_visible || self.file_visible {
            "↑↓ choose  Tab complete  Enter apply  Esc close"
        } else if self.pending {
            "Esc abort  Shift+Enter newline  ⌘P actions  ⌘B runtime"
        } else {
            "Enter send  Shift+Enter newline  ⌘P actions  ⌘B runtime"
        }
    }
}

pub fn work_summary(tasks: &[TaskInfo], sub_agents: &[SubAgentInfo]) -> Option<String> {
    let task_count = tasks
        .iter()
        .filter(|task| matches!(task.status, TaskStatus::Pending | TaskStatus::Running))
        .count();
    let agent_count = sub_agents
        .iter()
        .filter(|agent| {
            matches!(
                agent.status,
                SubAgentStatus::Spawning | SubAgentStatus::Running
            )
        })
        .count();
    let mut parts = Vec::new();
    if task_count > 0 {
        parts.push(format!(
            "{task_count} task{}",
            if task_count == 1 { "" } else { "s" }
        ));
    }
    if agent_count > 0 {
        parts.push(format!(
            "{agent_count} agent{}",
            if agent_count == 1 { "" } else { "s" }
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_summary_ignores_finished_items() {
        let tasks = vec![TaskInfo {
            id: "1".into(),
            kind: crate::runtime::task_broker::TaskKind::Shell,
            label: "ls".into(),
            status: TaskStatus::Completed,
            started_at_ts: 0,
            finished_at_ts: Some(1),
            progress: None,
            error: None,
        }];
        assert_eq!(work_summary(&tasks, &[]), None);
    }

    #[test]
    fn work_summary_counts_running_tasks() {
        let tasks = vec![TaskInfo {
            id: "1".into(),
            kind: crate::runtime::task_broker::TaskKind::Shell,
            label: "ls".into(),
            status: TaskStatus::Running,
            started_at_ts: 0,
            finished_at_ts: None,
            progress: None,
            error: None,
        }];
        assert_eq!(work_summary(&tasks, &[]).as_deref(), Some("1 task"));
    }
}
