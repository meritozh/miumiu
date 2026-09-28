use std::collections::HashMap;
use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;

use super::slash::SlashRegistry;
use crate::agent::subagent::{SubAgentEvent, SubAgentInfo};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{
    ModelSummary, RhaiWorkflowSummary, SessionSnapshot, WorkflowSummary,
};
use crate::features::FeatureSnapshot;
use crate::llm::registry::KeySource;
use crate::llm::types::{ProviderId, RouteConfig};
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use crate::runtime::task_broker::{TaskEvent, TaskInfo};

pub(crate) const RIGHT_PANEL_WIDTH: u16 = 42;
pub(crate) const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(16);
pub(crate) const CONFIRMATION_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const MAX_ACTIVITY_ENTRIES: usize = 64;
pub(crate) const MAX_TASKS_ENTRIES: usize = 32;
pub(crate) const MAX_SUB_AGENTS_ENTRIES: usize = 32;
pub(crate) const MAX_INPUT_HISTORY_ENTRIES: usize = 100;
pub(crate) const MAX_COMPOSER_INPUT_ROWS: usize = 6;

/// Maximum number of slash completion items shown in the popup at once.
/// The popup is a virtual list: if there are more matches, the user can
/// scroll through them with Up/Down (or the mouse wheel).
pub(crate) const SLASH_MAX_VISIBLE: usize = 10;
pub(crate) const FILE_MAX_VISIBLE: usize = 10;
pub(crate) const SESSION_MAX_VISIBLE: usize = 6;

pub(crate) type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

#[derive(Debug, Clone)]
pub(crate) struct SkillEntry {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) preview: String,
    pub(crate) content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusPane {
    Conversation,
    Input,
    RightPanel,
}

#[derive(Debug, Clone)]
pub(crate) struct ProviderSummary {
    pub(crate) id: ProviderId,
    pub(crate) key_source: KeySource,
    pub(crate) enabled: bool,
    pub(crate) model_count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct SessionPickerEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) preview: String,
    pub(crate) status: String,
    pub(crate) turn_count: usize,
    pub(crate) updated_at_ts: u64,
    pub(crate) live: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LayoutState {
    pub(crate) conversation: Rect,
    pub(crate) right_panel: Rect,
    pub(crate) input: Rect,
    pub(crate) slash_popup: Rect,
    pub(crate) session_popup: Rect,
    pub(crate) detail_overlay: Rect,
}

#[derive(Debug, Clone)]
pub(crate) struct ConversationHit {
    pub(crate) row: u16,
    pub(crate) key: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ConversationBlockLayout {
    pub(crate) key: String,
    pub(crate) start_line: usize,
    pub(crate) line_count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct DetailOverlay {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) scroll: usize,
    pub(crate) max_scroll: usize,
}

pub(crate) enum AppEvent {
    Conversation(ConversationEvent),
    Task(TaskEvent),
    SubAgent(SubAgentEvent),
    RuntimeResync {
        session: SessionSnapshot,
        tasks: Vec<TaskInfo>,
        sub_agents: Vec<SubAgentInfo>,
    },
    DaemonUnavailable(String),
    DaemonResult {
        operation_id: u64,
        result: Result<String, String>,
    },
    TurnFinished {
        client_turn_id: u64,
        result: Result<()>,
    },
    /// Streaming token usage for an in-flight chat turn. Carries the session it
    /// was produced for so the desktop engine can drop it after a session switch.
    Usage {
        session: String,
        usage: crate::agent::types::TokenUsage,
    },
    Crossterm(crossterm::event::Event),
}

pub(crate) struct ChatTuiApp {
    pub(crate) daemon: Arc<DaemonClient>,
    pub(crate) bundle_name: String,
    pub(crate) feature_snapshot: FeatureSnapshot,
    pub(crate) workspace_root: PathBuf,
    pub(crate) tools: Vec<crate::agent::types::AgentTool>,
    pub(crate) models: Vec<ModelSummary>,
    pub(crate) chat_route: Option<RouteConfig>,
    pub(crate) workflows: Vec<WorkflowSummary>,
    pub(crate) rhai_workflows: Vec<RhaiWorkflowSummary>,
    pub(crate) layout: LayoutState,
    pub(crate) events_tx: mpsc::Sender<AppEvent>,
    pub(crate) events_rx: mpsc::Receiver<AppEvent>,
    pub(crate) runtime_subscriber: Option<tokio::task::AbortHandle>,
    pub(crate) conversation: Vec<ConversationTurnRecord>,
    pub(crate) activity: Vec<String>,
    pub(crate) tasks: Vec<TaskInfo>,
    pub(crate) sub_agents: Vec<SubAgentInfo>,
    /// Provider snapshot built from the registry at startup and refreshed by
    /// `/reload` for the runtime settings that command supports.
    pub(crate) providers: Vec<ProviderSummary>,
    pub(crate) input: String,
    pub(crate) cursor: usize,
    pub(crate) input_history: Vec<String>,
    pub(crate) history_index: Option<usize>,
    pub(crate) history_draft: String,
    /// First visible logical line in the conversation view. Clamped to
    /// `[0, conversation_max_scroll]` during draw.
    pub(crate) conversation_scroll: usize,
    /// Cached upper bound for `conversation_scroll`, computed each draw so the
    /// scroll methods can clamp without re-measuring the transcript.
    pub(crate) conversation_max_scroll: usize,
    pub(crate) right_panel_scroll: usize,
    /// When true, new assistant output auto-scrolls the conversation to the
    /// bottom. Set to false when the user manually scrolls up; back to true
    /// when they scroll to the bottom again.
    pub(crate) follow_latest: bool,
    /// Whether the right-hand panel (sub-agents, tasks, providers, activity)
    /// is expanded. Collapsed by default for a clean chat view.
    pub(crate) panel_visible: bool,
    pub(crate) focus: FocusPane,
    /// The daemon-owned active session selected by this TUI client.
    pub(crate) active_session: String,
    pub(crate) session_conversations: HashMap<String, Vec<ConversationTurnRecord>>,
    pub(crate) known_sessions: Vec<String>,
    pub(crate) session_picker_open: bool,
    pub(crate) session_picker_query: String,
    pub(crate) session_picker_entries: Vec<SessionPickerEntry>,
    pub(crate) session_picker_matches: Vec<SessionPickerEntry>,
    pub(crate) session_picker_selected: usize,
    pub(crate) session_picker_scroll: usize,
    pub(crate) redo_inputs: Vec<String>,
    pub(crate) active_skill: Option<String>,
    pub(crate) active_agent: Option<String>,
    /// Latest streaming usage for the current session; cleared on session switch.
    pub(crate) last_usage: Option<crate::agent::types::TokenUsage>,
    pub(crate) thinking_visible: bool,
    pub(crate) selected_block: Option<String>,
    pub(crate) expansion_overrides: HashMap<String, bool>,
    pub(crate) all_operational_expanded: bool,
    pub(crate) selection_needs_reveal: bool,
    pub(crate) conversation_hits: Vec<ConversationHit>,
    pub(crate) conversation_block_layouts: Vec<ConversationBlockLayout>,
    pub(crate) detail_overlay: Option<DetailOverlay>,
    pub(crate) pending: bool,
    pub(crate) next_client_turn_id: u64,
    pub(crate) pending_turn_id: Option<u64>,
    pub(crate) next_daemon_operation_id: u64,
    pub(crate) pending_daemon_operation_id: Option<u64>,
    pub(crate) clear_armed_until: Option<Instant>,
    pub(crate) quit_armed_until: Option<Instant>,
    pub(crate) should_quit: bool,
    pub(crate) skills: Vec<SkillEntry>,
    pub(crate) agents: Vec<String>,
    pub(crate) slash_registry: SlashRegistry,
    pub(crate) slash_matches: Vec<super::slash::SlashEntry>,
    pub(crate) slash_selected: usize,
    /// First visible item in the slash completion popup's scroll window.
    /// The popup is a virtual list: only a window of up to
    /// `SLASH_MAX_VISIBLE` items is rendered, and this offset tracks which
    /// item the window starts at.
    pub(crate) slash_scroll: usize,
    pub(crate) file_candidates: Vec<String>,
    pub(crate) file_candidates_loaded: bool,
    pub(crate) file_matches: Vec<String>,
    pub(crate) file_selected: usize,
    pub(crate) file_scroll: usize,
}
