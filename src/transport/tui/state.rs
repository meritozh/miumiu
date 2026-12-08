use std::collections::HashMap;
use std::io::Stdout;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;
use tokio::sync::mpsc;

use super::slash::SlashRegistry;
use crate::agent::subagent::{SubAgentEvent, SubAgentInfo};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{ModelSummary, ProviderSummary, RhaiWorkflowSummary, SessionSnapshot};
use crate::llm::types::RouteConfig;
use crate::runtime::conversation::{ConversationEvent, ConversationTurnRecord};
use miumiu_contracts::progress::{TaskEvent, TaskInfo};

pub(crate) const RIGHT_PANEL_WIDTH: u16 = 42;
pub(crate) const EVENT_POLL_TIMEOUT: Duration = Duration::from_millis(16);
pub(crate) const CONFIRMATION_WINDOW: Duration = Duration::from_secs(5);
pub(crate) const MAX_ACTIVITY_ENTRIES: usize = 64;
pub(crate) const MAX_TASKS_ENTRIES: usize = 32;
pub(crate) const MAX_SUB_AGENTS_ENTRIES: usize = 32;
pub(crate) const MAX_INPUT_HISTORY_ENTRIES: usize = 100;
pub(crate) const MAX_COMPOSER_INPUT_ROWS: usize = 6;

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
pub(crate) struct SessionPickerEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) preview: String,
    pub(crate) turn_count: usize,
    pub(crate) updated_at_ts: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct PopupList<T> {
    pub(crate) items: Vec<T>,
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
}

impl<T> Default for PopupList<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            selected: 0,
            scroll: 0,
        }
    }
}

impl<T> PopupList<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.selected = 0;
        self.scroll = 0;
    }

    pub(crate) fn set_items(&mut self, items: Vec<T>) {
        self.items = items;
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
        self.scroll = 0;
    }

    pub(crate) fn select_next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }

    pub(crate) fn select_prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
        }
    }

    pub(crate) fn clamp_scroll(&mut self, visible: usize) {
        let total = self.items.len();
        if total == 0 {
            self.scroll = 0;
            return;
        }
        let visible = visible.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected - visible + 1;
        }
        self.scroll = self.scroll.min(total.saturating_sub(visible));
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LayoutState {
    pub(crate) conversation: Rect,
    pub(crate) right_panel: Rect,
    pub(crate) input: Rect,
    pub(crate) active_popup: Rect,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArmedConfirmation {
    Clear,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingOp {
    Turn(u64),
    Daemon(u64),
}

pub(crate) enum AppEvent {
    Harness(String, crate::daemon::harness::SessionHarnessView),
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
        result: Result<(), String>,
    },
    Crossterm(crossterm::event::Event),
}

pub(crate) struct ChatTuiApp {
    pub(crate) daemon: Arc<DaemonClient>,
    pub(crate) harness: crate::daemon::harness::SessionHarnessView,
    pub(crate) next_harness: crate::harness::HarnessSelection,
    pub(crate) inspected_attempt: Option<(crate::harness::ledger::AttemptKey, u64)>,
    pub(crate) retry_submission: Option<crate::daemon::client::ChatSubmission>,
    pub(crate) tools: Vec<crate::agent::types::AgentTool>,
    pub(crate) models: Vec<ModelSummary>,
    pub(crate) chat_route: Option<RouteConfig>,
    pub(crate) rhai_workflows: Vec<RhaiWorkflowSummary>,
    pub(crate) layout: LayoutState,
    pub(crate) events_tx: mpsc::Sender<AppEvent>,
    pub(crate) events_rx: mpsc::Receiver<AppEvent>,
    pub(crate) runtime_subscriber: Option<tokio::task::AbortHandle>,
    pub(crate) conversation: Vec<ConversationTurnRecord>,
    pub(crate) activity: Vec<String>,
    pub(crate) tasks: Vec<TaskInfo>,
    pub(crate) sub_agents: Vec<SubAgentInfo>,
    pub(crate) providers: Vec<ProviderSummary>,
    pub(crate) input: String,
    pub(crate) cursor: usize,
    pub(crate) input_history: Vec<String>,
    pub(crate) history_index: Option<usize>,
    pub(crate) history_draft: String,
    pub(crate) conversation_scroll: usize,
    pub(crate) conversation_max_scroll: usize,
    pub(crate) right_panel_scroll: usize,
    pub(crate) follow_latest: bool,
    pub(crate) panel_visible: bool,
    pub(crate) focus: FocusPane,
    pub(crate) active_session: String,
    pub(crate) session_conversations: HashMap<String, Vec<ConversationTurnRecord>>,
    pub(crate) known_sessions: Vec<String>,
    pub(crate) session_picker_open: bool,
    pub(crate) session_picker_query: String,
    pub(crate) session_picker_entries: Vec<SessionPickerEntry>,
    pub(crate) session_picker: PopupList<SessionPickerEntry>,
    pub(crate) redo_inputs: Vec<String>,
    pub(crate) active_skill: Option<String>,
    pub(crate) active_agent: Option<String>,
    pub(crate) thinking_visible: bool,
    pub(crate) selected_block: Option<String>,
    pub(crate) expansion_overrides: HashMap<String, bool>,
    pub(crate) all_operational_expanded: bool,
    pub(crate) selection_needs_reveal: bool,
    pub(crate) conversation_hits: Vec<ConversationHit>,
    pub(crate) conversation_block_layouts: Vec<ConversationBlockLayout>,
    pub(crate) detail_overlay: Option<DetailOverlay>,
    pub(crate) pending_op: Option<PendingOp>,
    pub(crate) next_op_id: u64,
    pub(crate) armed: Option<(ArmedConfirmation, Instant)>,
    pub(crate) should_quit: bool,
    pub(crate) skills: Vec<SkillEntry>,
    pub(crate) agents: Vec<String>,
    pub(crate) slash_registry: SlashRegistry,
    pub(crate) slash_popup: PopupList<super::slash::SlashEntry>,
    pub(crate) file_candidates: Option<Vec<String>>,
    pub(crate) file_popup: PopupList<String>,
}

impl ChatTuiApp {
    pub(crate) fn is_pending(&self) -> bool {
        self.pending_op.is_some()
    }

    pub(crate) fn next_op_id(&mut self) -> u64 {
        self.next_op_id = self.next_op_id.wrapping_add(1);
        self.next_op_id
    }

    pub(crate) fn armed_as(&self, kind: ArmedConfirmation, now: Instant) -> bool {
        matches!(self.armed, Some((k, deadline)) if k == kind && deadline >= now)
    }

    pub(crate) fn next_confirmation_deadline(&self) -> Option<Instant> {
        self.armed.map(|(_, deadline)| deadline)
    }

    pub(crate) fn expire_confirmations(&mut self, now: Instant) {
        if self.armed.is_some_and(|(_, deadline)| deadline <= now) {
            self.armed = None;
        }
    }
}

#[cfg(test)]
pub(crate) fn stub_app() -> ChatTuiApp {
    use crate::daemon::protocol::DaemonBootstrap;
    use crate::features::FeatureSnapshot;
    use crate::llm::registry::{KeySource, ModelSource};
    use crate::llm::types::{
        Capabilities, Modalities, Modality, ModelInfo, ModelLimit, ProviderId,
    };
    use crate::memory::paths::RuntimePaths;
    use crate::runtime::metrics::MetricsSnapshot;

    let bootstrap = DaemonBootstrap {
        api_version: 1,
        process_id: 1,
        bundle_name: "standard".to_string(),
        compiled_features: Vec::new(),
        data_root: ".".to_string(),
        workspace_root: ".".to_string(),
        default_session_id: "default".to_string(),
        feature_snapshot: FeatureSnapshot::default(),
        tools: Vec::new(),
        projects: Vec::new(),
        sessions: Vec::new(),
        tasks: Vec::new(),
        sub_agents: Vec::new(),
        providers: vec![ProviderSummary {
            id: ProviderId::OpenRouter,
            key_source: KeySource::Config,
            enabled: true,
            authenticated: true,
            model_count: 1,
        }],
        models: vec![ModelSummary {
            info: ModelInfo {
                id: "vendor/model".to_string(),
                name: "Model".to_string(),
                provider: ProviderId::OpenRouter,
                family: None,
                limit: ModelLimit {
                    context: 4096,
                    output: 512,
                    input: None,
                },
                capabilities: Capabilities {
                    tools: true,
                    reasoning: true,
                    attachment: false,
                    modalities: Modalities {
                        input: vec![Modality::Text],
                        output: vec![Modality::Text],
                    },
                },
                cost: None,
            },
            source: ModelSource::UserOverride,
            selectable: true,
        }],
        chat_route: Some(RouteConfig {
            provider: "openrouter".to_string(),
            model: "vendor/model".to_string(),
            fallback: None,
            reasoning_effort: None,
        }),
        metrics: MetricsSnapshot {
            uptime_secs: 0,
            turns_processed: 0,
            tool_calls: 0,
            tool_errors: 0,
            memory_writes: 0,
            memory_reads: 0,
            dream_cycles: 0,
            tokens_used: 0,
            active_turns: 0,
        },
        mcp: Vec::new(),
        skills: Vec::new(),
        rhai_workflows: Vec::new(),
    };
    ChatTuiApp::new(
        Arc::new(DaemonClient::disconnected_for_test()),
        bootstrap,
        RuntimePaths::resolve("."),
    )
}
