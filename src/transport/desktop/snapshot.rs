use std::sync::Arc;
use std::time::Instant;

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::llm::registry::KeySource as BackendKeySource;
use crate::runtime::conversation::ConversationTurnRecord;
use crate::runtime::task_broker::{TaskInfo, TaskStatus};
use crate::transport::tui::slash::SlashEntry;
use crate::transport::tui::state::{ChatTuiApp, DetailOverlay, SessionPickerEntry, SkillEntry};
use crate::transport::tui::timeline::{build_timeline, TimelineBlock};

/// Connection lifecycle observed by the desktop shell. The daemon is the only
/// source of truth; this is presentation state over the HTTP/SSE link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionPhase {
    Starting,
    Ready,
    Error,
    Disconnected,
}

#[derive(Debug, Clone)]
pub(crate) struct DesktopConnection {
    pub(crate) phase: ConnectionPhase,
    /// Safe, non-secret detail. Empty when ready.
    pub(crate) message: String,
}

impl Default for DesktopConnection {
    fn default() -> Self {
        Self {
            phase: ConnectionPhase::Starting,
            message: "Starting MiuMiu…".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ContextItemView {
    pub(crate) label: String,
    pub(crate) detail: String,
}

/// One of the backend's context layers. When the daemon does not expose a
/// layer, `provided` is false and the UI shows "not provided" instead of
/// fabricating statistics.
#[derive(Debug, Clone)]
pub(crate) struct ContextLayer {
    pub(crate) title: &'static str,
    pub(crate) provided: bool,
    pub(crate) note: Option<String>,
    pub(crate) items: Vec<ContextItemView>,
    #[allow(
        dead_code,
        reason = "Displayed by the details panel when a layer exposes revision"
    )]
    pub(crate) revision: Option<u64>,
    #[allow(
        dead_code,
        reason = "Displayed by the details panel when a layer exposes a watermark"
    )]
    pub(crate) watermark: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ContextView {
    pub(crate) stable: ContextLayer,
    pub(crate) prefix: ContextLayer,
    pub(crate) working: ContextLayer,
}

impl Default for ContextView {
    fn default() -> Self {
        Self {
            stable: ContextLayer {
                title: "L1 · Model window",
                provided: false,
                note: Some("hot model window not exposed to desktop".to_string()),
                items: Vec::new(),
                revision: None,
                watermark: None,
            },
            prefix: ContextLayer {
                title: "L3 · MMDB history",
                provided: false,
                note: Some("history window not loaded".to_string()),
                items: Vec::new(),
                revision: None,
                watermark: None,
            },
            working: ContextLayer {
                title: "L2 · Working context",
                // The working-context snapshot has no independent daemon route
                // yet; do not fabricate goal/plan/refs until one is added.
                provided: false,
                note: Some("working context snapshot not exposed to this daemon".to_string()),
                items: Vec::new(),
                revision: None,
                watermark: None,
            },
        }
    }
}

/// Prompt-cache observation. `None` means the provider did not report cache
/// usage; never derive a hit rate from absence.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CacheObservation {
    pub(crate) cached_input_tokens: Option<u64>,
    pub(crate) input_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct MemoryRecordView {
    #[allow(dead_code, reason = "Surfaced in the memory detail panel")]
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) preview: String,
    #[allow(dead_code, reason = "Surfaced in the memory detail panel")]
    pub(crate) revision: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DesktopMemory {
    pub(crate) records: Vec<MemoryRecordView>,
    pub(crate) note: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ModelOptionView {
    pub(crate) provider: String,
    pub(crate) model: String,
}

/// Mirror of `llm::registry::KeySource` without the wrapped env value, so the
/// UI never sees a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeySource {
    None,
    Env,
    Config,
    Subscription,
}

impl From<BackendKeySource> for KeySource {
    fn from(value: BackendKeySource) -> Self {
        match value {
            BackendKeySource::None => KeySource::None,
            BackendKeySource::Env(_) => KeySource::Env,
            BackendKeySource::Config => KeySource::Config,
            BackendKeySource::Subscription => KeySource::Subscription,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ModelRouteView {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) available: Vec<ModelOptionView>,
    pub(crate) key_source: KeySource,
}

impl Default for ModelRouteView {
    fn default() -> Self {
        Self {
            provider: String::new(),
            model: String::new(),
            available: Vec::new(),
            key_source: KeySource::None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RefreshFlags {
    pub(crate) context: bool,
    pub(crate) memory: bool,
    pub(crate) route: bool,
}

/// Desktop-only presentation state that does not live in the shared TUI
/// controller. The engine mutates this and merges it into the snapshot.
#[derive(Clone, Default)]
pub(crate) struct GuiExtras {
    pub(crate) connection: DesktopConnection,
    pub(crate) context: ContextView,
    pub(crate) memory: DesktopMemory,
    pub(crate) model_route: ModelRouteView,
    pub(crate) refresh: RefreshFlags,
}

#[derive(Clone)]
pub(crate) struct ChatSnapshot {
    #[allow(
        dead_code,
        reason = "Revision remains part of the immutable snapshot contract"
    )]
    pub revision: u64,
    pub input_revision: u64,
    pub composer_text: String,
    #[allow(
        dead_code,
        reason = "Original turns remain available alongside rendered timeline blocks"
    )]
    pub conversation: Arc<Vec<ConversationTurnRecord>>,
    pub blocks: Arc<Vec<TimelineBlock>>,
    pub activity: Arc<Vec<String>>,
    pub tasks: Arc<Vec<TaskInfo>>,
    pub sub_agents: Arc<Vec<SubAgentInfo>>,
    pub session_id: String,
    pub session_entries: Arc<Vec<SessionPickerEntry>>,
    pub session_matches: Arc<Vec<SessionPickerEntry>>,
    #[allow(dead_code, reason = "Retains the full shared session picker snapshot")]
    pub session_picker_open: bool,
    #[allow(dead_code, reason = "Retains the full shared session picker snapshot")]
    pub session_picker_query: String,
    #[allow(dead_code, reason = "Retains the full shared session picker snapshot")]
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
    #[allow(
        dead_code,
        reason = "Retains active prompt context in the transport snapshot"
    )]
    pub active_skill: Option<String>,
    #[allow(
        dead_code,
        reason = "Retains active prompt context in the transport snapshot"
    )]
    pub active_agent: Option<String>,
    pub skills: Arc<Vec<SkillEntry>>,
    pub quit_armed: bool,
    pub clear_armed: bool,
    pub work_summary: Option<String>,
    pub boot_error: Option<String>,
    pub connection: DesktopConnection,
    pub context: ContextView,
    pub cache: CacheObservation,
    pub memory: DesktopMemory,
    pub model_route: ModelRouteView,
    pub refresh: RefreshFlags,
}

/// Derive the model route view from the shared controller's bootstrap data.
/// Never echoes API keys; only the key-source class is surfaced.
pub(crate) fn model_route_from_app(app: &ChatTuiApp) -> ModelRouteView {
    let (provider, model) = app
        .chat_route
        .as_ref()
        .map(|route| (route.provider.clone(), route.model.clone()))
        .unwrap_or_default();
    let key_source = app
        .providers
        .iter()
        .find(|p| p.id.as_route_name() == provider)
        .map(|p| KeySource::from(p.key_source.clone()))
        .unwrap_or(KeySource::None);
    let available = app
        .models
        .iter()
        .filter(|m| m.selectable)
        .map(|m| ModelOptionView {
            provider: m.info.provider.as_route_name().to_string(),
            model: m.info.id.clone(),
        })
        .collect();
    ModelRouteView {
        provider,
        model,
        available,
        key_source,
    }
}

impl ChatSnapshot {
    pub fn from_app(
        app: &ChatTuiApp,
        revision: u64,
        input_revision: u64,
        extras: &GuiExtras,
    ) -> Self {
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
            session_id: app.active_session.clone(),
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
            skills: Arc::new(app.skills.clone()),
            quit_armed: app.quit_armed_until.is_some_and(|deadline| deadline >= now),
            clear_armed: app
                .clear_armed_until
                .is_some_and(|deadline| deadline >= now),
            work_summary: work_summary(&app.tasks, &app.sub_agents),
            boot_error: None,
            connection: extras.connection.clone(),
            context: extras.context.clone(),
            cache: CacheObservation {
                cached_input_tokens: app.last_usage.as_ref().and_then(|u| u.cached_input_tokens),
                input_tokens: app.last_usage.as_ref().map(|u| u.input_tokens),
            },
            memory: extras.memory.clone(),
            model_route: if extras.model_route.provider.is_empty() {
                model_route_from_app(app)
            } else {
                extras.model_route.clone()
            },
            refresh: extras.refresh,
        }
    }

    /// Initial snapshot shown while the engine is still connecting.
    pub fn starting() -> Self {
        let mut snap = Self::boot_error(String::new());
        snap.boot_error = None;
        snap.connection = DesktopConnection {
            phase: ConnectionPhase::Starting,
            message: "Starting MiuMiu…".to_string(),
        };
        snap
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
            skills: Arc::new(Vec::new()),
            quit_armed: false,
            clear_armed: false,
            work_summary: None,
            boot_error: Some(message.clone()),
            connection: DesktopConnection {
                phase: ConnectionPhase::Error,
                message,
            },
            context: ContextView::default(),
            cache: CacheObservation::default(),
            memory: DesktopMemory::default(),
            model_route: ModelRouteView::default(),
            refresh: RefreshFlags::default(),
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

    #[test]
    fn disconnected_phase_is_distinct_from_error() {
        let conn = DesktopConnection {
            phase: ConnectionPhase::Disconnected,
            message: "bye".to_string(),
        };
        assert_eq!(conn.phase, ConnectionPhase::Disconnected);
        assert_ne!(conn.phase, ConnectionPhase::Error);
    }

    #[test]
    fn cache_none_when_no_usage_seen() {
        let c = CacheObservation::default();
        assert!(c.cached_input_tokens.is_none());
        assert!(c.input_tokens.is_none());
    }

    #[test]
    fn default_layers_are_not_provided() {
        let ctx = ContextView::default();
        assert!(!ctx.stable.provided);
        assert!(!ctx.working.provided);
        assert!(!ctx.prefix.provided);
    }
}
