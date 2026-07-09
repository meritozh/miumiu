use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::agent::subagent::{SubAgentEvent, SubAgentInfo};
use crate::agent::types::AgentEvent;
use crate::llm::registry::KeySource;
use crate::llm::types::ProviderId;
use crate::runtime::chat_runtime::{ChatRuntime, SessionAgent};
use crate::runtime::task_broker::{TaskEvent, TaskInfo};
use crate::transport::session::SessionManager;

use super::slash::SlashRegistry;

pub(super) const RIGHT_PANEL_WIDTH: u16 = 42;
pub(super) const TICK_RATE: Duration = Duration::from_millis(16);
pub(super) const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(16);
pub(super) const MAX_TRANSCRIPT_ENTRIES: usize = 256;
pub(super) const MAX_ACTIVITY_ENTRIES: usize = 64;
pub(super) const MAX_TASKS_ENTRIES: usize = 32;
pub(super) const MAX_SUB_AGENTS_ENTRIES: usize = 32;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone)]
pub(super) struct TranscriptEntry {
    pub(super) role: EntryRole,
    pub(super) title: String,
    pub(super) body: String,
    pub(super) streaming: bool,
}

#[derive(Debug, Clone)]
pub(super) struct ProviderSummary {
    pub(super) id: ProviderId,
    pub(super) key_source: KeySource,
    pub(super) enabled: bool,
    pub(super) model_count: usize,
}

#[derive(Debug, Clone, Default)]
pub(super) struct LayoutState {
    pub(super) conversation: Rect,
    pub(super) right_panel: Rect,
    pub(super) input: Rect,
    pub(super) slash_popup: Rect,
}

pub(super) enum AppEvent {
    Agent(AgentEvent),
    Task(TaskEvent),
    SubAgent(SubAgentEvent),
    TurnFinished(Result<()>),
    Crossterm(crossterm::event::Event),
}

pub(super) struct ChatTuiApp {
    pub(super) runtime: Arc<ChatRuntime>,
    pub(super) layout: LayoutState,
    pub(super) events_tx: mpsc::Sender<AppEvent>,
    pub(super) events_rx: mpsc::Receiver<AppEvent>,
    pub(super) transcript: Vec<TranscriptEntry>,
    pub(super) activity: Vec<String>,
    pub(super) tasks: Vec<TaskInfo>,
    pub(super) sub_agents: Vec<SubAgentInfo>,
    /// Provider snapshot built once from the registry at startup. Phase 2 has
    /// no hot reload — config changes still require restart.
    pub(super) providers: Vec<ProviderSummary>,
    pub(super) input: String,
    pub(super) cursor: usize,
    pub(super) conversation_scroll: u16,
    pub(super) right_panel_scroll: u16,
    pub(super) focus: FocusPane,
    pub(super) session: SessionManager,
    /// The currently active chat session (isolated agent + history). `/new`
    /// creates a fresh one and switches to it.
    pub(super) active_session: Arc<SessionAgent>,
    pub(super) active_skill: Option<String>,
    pub(super) active_agent: Option<String>,
    pub(super) pending: bool,
    pub(super) should_quit: bool,
    pub(super) skills: Vec<SkillEntry>,
    pub(super) agents: Vec<String>,
    pub(super) slash_registry: SlashRegistry,
    pub(super) slash_matches: Vec<super::slash::SlashEntry>,
    pub(super) slash_selected: usize,
}
