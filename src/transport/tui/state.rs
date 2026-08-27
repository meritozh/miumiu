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

pub(super) const RIGHT_PANEL_WIDTH: u16 = 42;
pub(super) const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(16);
pub(super) const CONFIRMATION_WINDOW: Duration = Duration::from_secs(5);
pub(super) const MAX_ACTIVITY_ENTRIES: usize = 64;
pub(super) const MAX_TASKS_ENTRIES: usize = 32;
pub(super) const MAX_SUB_AGENTS_ENTRIES: usize = 32;
pub(super) const MAX_INPUT_HISTORY_ENTRIES: usize = 100;
pub(super) const MAX_COMPOSER_INPUT_ROWS: usize = 6;

/// Maximum number of slash completion items shown in the popup at once.
/// The popup is a virtual list: if there are more matches, the user can
/// scroll through them with Up/Down (or the mouse wheel).
pub(super) const SLASH_MAX_VISIBLE: usize = 10;
pub(super) const FILE_MAX_VISIBLE: usize = 10;
pub(super) const SESSION_MAX_VISIBLE: usize = 6;

pub(super) type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

#[derive(Debug, Clone)]
pub(super) struct SkillEntry {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) preview: String,
    pub(super) content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FocusPane {
    Conversation,
    Input,
    RightPanel,
}

#[derive(Debug, Clone)]
pub(super) struct ProviderSummary {
    pub(super) id: ProviderId,
    pub(super) key_source: KeySource,
    pub(super) enabled: bool,
    pub(super) model_count: usize,
}

#[derive(Debug, Clone)]
pub(super) struct SessionPickerEntry {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) preview: String,
    pub(super) status: String,
    pub(super) turn_count: usize,
    pub(super) updated_at_ts: u64,
    pub(super) live: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LayoutState {
    pub(super) conversation: Rect,
    pub(super) right_panel: Rect,
    pub(super) input: Rect,
    pub(super) slash_popup: Rect,
    pub(super) session_popup: Rect,
    pub(super) detail_overlay: Rect,
}

#[derive(Debug, Clone)]
pub(super) struct ConversationHit {
    pub(super) row: u16,
    pub(super) key: String,
}

#[derive(Debug, Clone)]
pub(super) struct ConversationBlockLayout {
    pub(super) key: String,
    pub(super) start_line: usize,
    pub(super) line_count: usize,
}

#[derive(Debug, Clone)]
pub(super) struct DetailOverlay {
    pub(super) title: String,
    pub(super) body: String,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
}

pub(super) enum AppEvent {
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
    Crossterm(crossterm::event::Event),
}

pub(super) struct ChatTuiApp {
    pub(super) daemon: Arc<DaemonClient>,
    pub(super) bundle_name: String,
    pub(super) feature_snapshot: FeatureSnapshot,
    pub(super) workspace_root: PathBuf,
    pub(super) tools: Vec<crate::agent::types::AgentTool>,
    pub(super) models: Vec<ModelSummary>,
    pub(super) chat_route: Option<RouteConfig>,
    pub(super) workflows: Vec<WorkflowSummary>,
    pub(super) rhai_workflows: Vec<RhaiWorkflowSummary>,
    pub(super) layout: LayoutState,
    pub(super) events_tx: mpsc::Sender<AppEvent>,
    pub(super) events_rx: mpsc::Receiver<AppEvent>,
    pub(super) runtime_subscriber: Option<tokio::task::AbortHandle>,
    pub(super) conversation: Vec<ConversationTurnRecord>,
    pub(super) activity: Vec<String>,
    pub(super) tasks: Vec<TaskInfo>,
    pub(super) sub_agents: Vec<SubAgentInfo>,
    /// Provider snapshot built from the registry at startup and refreshed by
    /// `/reload` for the runtime settings that command supports.
    pub(super) providers: Vec<ProviderSummary>,
    pub(super) input: String,
    pub(super) cursor: usize,
    pub(super) input_history: Vec<String>,
    pub(super) history_index: Option<usize>,
    pub(super) history_draft: String,
    /// First visible logical line in the conversation view. Clamped to
    /// `[0, conversation_max_scroll]` during draw.
    pub(super) conversation_scroll: usize,
    /// Cached upper bound for `conversation_scroll`, computed each draw so the
    /// scroll methods can clamp without re-measuring the transcript.
    pub(super) conversation_max_scroll: usize,
    pub(super) right_panel_scroll: usize,
    /// When true, new assistant output auto-scrolls the conversation to the
    /// bottom. Set to false when the user manually scrolls up; back to true
    /// when they scroll to the bottom again.
    pub(super) follow_latest: bool,
    /// Whether the right-hand panel (sub-agents, tasks, providers, activity)
    /// is expanded. Collapsed by default for a clean chat view.
    pub(super) panel_visible: bool,
    pub(super) focus: FocusPane,
    /// The daemon-owned active session selected by this TUI client.
    pub(super) active_session: String,
    pub(super) session_conversations: HashMap<String, Vec<ConversationTurnRecord>>,
    pub(super) known_sessions: Vec<String>,
    pub(super) session_picker_open: bool,
    pub(super) session_picker_query: String,
    pub(super) session_picker_entries: Vec<SessionPickerEntry>,
    pub(super) session_picker_matches: Vec<SessionPickerEntry>,
    pub(super) session_picker_selected: usize,
    pub(super) session_picker_scroll: usize,
    pub(super) redo_inputs: Vec<String>,
    pub(super) active_skill: Option<String>,
    pub(super) active_agent: Option<String>,
    pub(super) thinking_visible: bool,
    pub(super) selected_block: Option<String>,
    pub(super) expansion_overrides: HashMap<String, bool>,
    pub(super) all_operational_expanded: bool,
    pub(super) selection_needs_reveal: bool,
    pub(super) conversation_hits: Vec<ConversationHit>,
    pub(super) conversation_block_layouts: Vec<ConversationBlockLayout>,
    pub(super) detail_overlay: Option<DetailOverlay>,
    pub(super) pending: bool,
    pub(super) next_client_turn_id: u64,
    pub(super) pending_turn_id: Option<u64>,
    pub(super) next_daemon_operation_id: u64,
    pub(super) pending_daemon_operation_id: Option<u64>,
    pub(super) clear_armed_until: Option<Instant>,
    pub(super) quit_armed_until: Option<Instant>,
    pub(super) should_quit: bool,
    pub(super) skills: Vec<SkillEntry>,
    pub(super) agents: Vec<String>,
    pub(super) slash_registry: SlashRegistry,
    pub(super) slash_matches: Vec<super::slash::SlashEntry>,
    pub(super) slash_selected: usize,
    /// First visible item in the slash completion popup's scroll window.
    /// The popup is a virtual list: only a window of up to
    /// `SLASH_MAX_VISIBLE` items is rendered, and this offset tracks which
    /// item the window starts at.
    pub(super) slash_scroll: usize,
    pub(super) file_candidates: Vec<String>,
    pub(super) file_candidates_loaded: bool,
    pub(super) file_matches: Vec<String>,
    pub(super) file_selected: usize,
    pub(super) file_scroll: usize,
}
