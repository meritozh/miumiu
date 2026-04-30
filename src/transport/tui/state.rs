use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;

use crate::agent::types::AgentEvent;
use crate::runtime::chat_runtime::ChatRuntime;
use crate::transport::session::SessionManager;

use super::slash::SlashRegistry;

pub(super) const SIDEBAR_WIDTH: u16 = 34;
pub(super) const TICK_RATE: Duration = Duration::from_millis(16);
pub(super) const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(16);
pub(super) const MAX_TRANSCRIPT_ENTRIES: usize = 256;
pub(super) const MAX_ACTIVITY_ENTRIES: usize = 64;

pub(super) type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

#[derive(Debug, Clone)]
pub(super) struct SkillEntry {
    pub(super) name: String,
    pub(super) path: PathBuf,
    pub(super) preview: String,
    pub(super) content: String,
}

#[derive(Debug, Clone)]
pub(super) struct SidebarAction {
    pub(super) line_index: usize,
    pub(super) action: SidebarActionKind,
}

#[derive(Debug, Clone)]
pub(super) enum SidebarActionKind {
    Command(String),
    Skill(String),
    Agent(String),
    Tool(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FocusPane {
    Conversation,
    Input,
    Sidebar,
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

#[derive(Debug, Clone, Default)]
pub(super) struct LayoutState {
    pub(super) conversation: Rect,
    pub(super) sidebar: Rect,
    pub(super) input: Rect,
    pub(super) slash_popup: Rect,
    pub(super) sidebar_actions: Vec<SidebarAction>,
}

pub(super) enum AppEvent {
    Agent(AgentEvent),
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
    pub(super) input: String,
    pub(super) cursor: usize,
    pub(super) conversation_scroll: u16,
    pub(super) sidebar_scroll: u16,
    pub(super) focus: FocusPane,
    pub(super) session: SessionManager,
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
