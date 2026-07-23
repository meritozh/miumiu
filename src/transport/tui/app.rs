use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use tokio::sync::mpsc;

use crate::agent::subagent::{SubAgentEvent, SubAgentStatus};
use crate::agent::types::AgentEvent;
use crate::memory::paths::RuntimePaths;
use crate::runtime::chat_runtime::ChatRuntime;
use crate::runtime::memory_writeback;
use crate::runtime::task_broker::{TaskEvent, TaskStatus};

use super::commands::build_prompt;
use super::slash::SlashRegistry;
use super::state::{
    AppEvent, ChatTuiApp, EntryRole, FocusPane, TuiTerminal, EVENT_POLL_TIMEOUT,
    MAX_ACTIVITY_ENTRIES, MAX_SUB_AGENTS_ENTRIES, MAX_TASKS_ENTRIES, MAX_TRANSCRIPT_ENTRIES,
    TICK_RATE,
};
use super::support::{
    extract_agent_mention, load_agents, load_skill_entries, rect_contains, restore_terminal,
    setup_terminal, trim_vec,
};

pub(super) async fn run(paths: RuntimePaths) -> Result<()> {
    let runtime = Arc::new(ChatRuntime::start(&paths).await?);
    let mut app = ChatTuiApp::new(runtime.clone(), paths);
    let result = app.run().await;
    runtime.shutdown(std::time::Duration::from_secs(10)).await?;
    result
}

impl ChatTuiApp {
    pub(super) fn new(runtime: Arc<ChatRuntime>, paths: RuntimePaths) -> Self {
        let (events_tx, events_rx) = mpsc::channel(256);
        let skills = load_skill_entries(runtime.skills.as_ref());
        let agents = load_agents(Path::new(&paths.agents_dir));
        let slash_registry = SlashRegistry::new().register_defaults(&skills);
        // Seed runtime panes from broker/registry snapshots so reopened TUIs
        // (or future reconnects) don't start blank if producers are already
        // running.
        let tasks = runtime.task_broker.snapshot();
        let sub_agents = runtime.sub_agents.snapshot();
        let providers: Vec<super::state::ProviderSummary> = runtime
            .llm_registry
            .list_providers()
            .into_iter()
            .map(|p| super::state::ProviderSummary {
                id: p.id,
                key_source: p.key_source.clone(),
                enabled: p.enabled,
                model_count: p.model_count,
            })
            .collect();
        let mut app = Self {
            runtime: runtime.clone(),
            layout: Default::default(),
            events_tx,
            events_rx,
            transcript: Vec::new(),
            activity: Vec::new(),
            tasks,
            sub_agents,
            providers,
            input: String::new(),
            cursor: 0,
            conversation_scroll: 0,
            conversation_max_scroll: 0,
            right_panel_scroll: 0,
            follow_latest: true,
            panel_visible: false,
            focus: FocusPane::Input,
            active_session: runtime.default_session().clone(),
            session_transcripts: std::collections::HashMap::new(),
            known_sessions: vec!["default".to_string()],
            redo_inputs: Vec::new(),
            active_skill: None,
            active_agent: None,
            pending: false,
            should_quit: false,
            skills,
            agents,
            slash_registry,
            slash_matches: Vec::new(),
            slash_selected: 0,
            slash_scroll: 0,
            file_candidates: Vec::new(),
            file_candidates_loaded: false,
            file_matches: Vec::new(),
            file_selected: 0,
            file_scroll: 0,
        };
        app.push_system_message(
            "Welcome to miumiu chat. Right panel shows sub-agents, background tasks, and runtime activity. Type `/help` for commands, `@agent` to route, `@path` to attach a file, or `!cmd` to run shell.",
        );
        app.refresh_slash_matches();
        app.spawn_runtime_subscribers();
        app
    }

    /// Spawn long-lived subscribers that fan-in TaskBroker and SubAgentRegistry
    /// broadcast events into the same `AppEvent` channel the rest of the TUI
    /// uses. These live for the duration of the app; the per-turn `Agent`
    /// subscriber in `start_turn` is separate and terminates on `Done`/`Error`.
    fn spawn_runtime_subscribers(&self) {
        let broker_rx = self.runtime.task_broker.subscribe();
        let broker_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let mut rx = broker_rx;
            while let Ok(event) = rx.recv().await {
                if broker_tx.send(AppEvent::Task(event)).await.is_err() {
                    break;
                }
            }
        });

        let agents_rx = self.runtime.sub_agents.subscribe();
        let agents_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let mut rx = agents_rx;
            while let Ok(event) = rx.recv().await {
                if agents_tx.send(AppEvent::SubAgent(event)).await.is_err() {
                    break;
                }
            }
        });
    }

    async fn run(&mut self) -> Result<()> {
        let mut terminal = setup_terminal()?;
        let loop_result = self.run_loop(&mut terminal).await;
        let restore_result = restore_terminal(&mut terminal);
        loop_result?;
        restore_result?;
        Ok(())
    }

    async fn run_loop(&mut self, terminal: &mut TuiTerminal) -> Result<()> {
        // Crossterm's event::read is blocking; running it directly in a tokio
        // task pins a worker. Move it to a dedicated OS thread that pushes into
        // the existing AppEvent channel so the async loop only does selects.
        let crossterm_tx = self.events_tx.clone();
        let crossterm_thread = std::thread::spawn(move || loop {
            match event::poll(EVENT_POLL_TIMEOUT) {
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        if crossterm_tx.blocking_send(AppEvent::Crossterm(ev)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => continue,
                Err(_) => break,
            }
        });

        let mut redraw = tokio::time::interval(TICK_RATE);
        redraw.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while !self.should_quit {
            tokio::select! {
                _ = redraw.tick() => {
                    terminal.draw(|frame| self.draw(frame))?;
                }
                Some(event) = self.events_rx.recv() => {
                    self.handle_app_event(event).await?;
                }
            }
        }

        // Channel drop will cause the crossterm thread to exit on next send.
        drop(crossterm_thread);
        Ok(())
    }

    async fn handle_app_event(&mut self, event: AppEvent) -> Result<()> {
        match event {
            AppEvent::Agent(agent_event) => self.handle_agent_event(agent_event),
            AppEvent::Task(task_event) => self.apply_task_event(task_event),
            AppEvent::SubAgent(subagent_event) => self.apply_subagent_event(subagent_event),
            AppEvent::TurnFinished(result) => {
                self.pending = false;
                if let Err(error) = result {
                    self.push_system_message(&format!("Turn failed: {error}"));
                }
            }
            AppEvent::Crossterm(ev) => match ev {
                CrosstermEvent::Key(key) => self.handle_key_event(key).await?,
                CrosstermEvent::Mouse(mouse) => self.handle_mouse_event(mouse).await?,
                CrosstermEvent::Resize(_, _) => {}
                CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => {}
                CrosstermEvent::Paste(text) => {
                    self.insert_text(&text);
                    self.refresh_file_matches().await;
                }
            },
        }
        Ok(())
    }

    async fn handle_key_event(&mut self, key: KeyEvent) -> Result<()> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            // Abort any in-flight turn before quitting so the agent stops
            // making LLM calls and tool executions during shutdown.
            if self.pending {
                self.active_session.agent.abort();
                self.push_system_message("Aborting current turn…");
            }
            self.should_quit = true;
            return Ok(());
        }

        // Ctrl+P toggles the right-hand panel (sub-agents, tasks, providers,
        // activity). Collapsed by default to give the conversation full width.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            self.toggle_panel();
            return Ok(());
        }

        match key.code {
            KeyCode::Tab => {
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    let _ = self.apply_selected_slash_completion();
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    let _ = self.apply_selected_file_completion();
                } else {
                    self.focus = match self.focus {
                        FocusPane::Conversation => FocusPane::Input,
                        FocusPane::Input => FocusPane::RightPanel,
                        FocusPane::RightPanel => FocusPane::Conversation,
                    };
                    // Auto-expand the panel when cycling focus into it so the
                    // user can actually see what they're navigating.
                    if self.focus == FocusPane::RightPanel {
                        self.panel_visible = true;
                    }
                }
            }
            KeyCode::Esc => {
                if !self.pending {
                    self.input.clear();
                    self.cursor = 0;
                    self.refresh_slash_matches();
                    self.clear_file_matches();
                }
            }
            KeyCode::Up => {
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    self.select_previous_slash();
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    self.select_previous_file();
                } else {
                    self.scroll_up();
                }
            }
            KeyCode::Down => {
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    self.select_next_slash();
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    self.select_next_file();
                } else {
                    self.scroll_down();
                }
            }
            KeyCode::PageUp => self.page_up(),
            KeyCode::PageDown => self.page_down(),
            _ => {
                if self.focus == FocusPane::Input {
                    self.handle_input_key(key).await?;
                }
            }
        }

        Ok(())
    }

    async fn handle_input_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Enter => {
                if self.should_complete_slash_on_enter() {
                    let _ = self.apply_selected_slash_completion();
                } else if self.file_popup_visible() && self.should_complete_file_on_enter() {
                    let _ = self.apply_selected_file_completion();
                } else {
                    self.submit_input().await?;
                }
            }
            KeyCode::Backspace if self.cursor > 0 => {
                // cursor is a character index; remove one full character
                // (which may span multiple UTF-8 bytes) before it.
                self.cursor -= 1;
                let byte_start = self.char_to_byte(self.cursor);
                let byte_end = self.char_to_byte(self.cursor + 1);
                self.input.drain(byte_start..byte_end);
                self.refresh_slash_matches();
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                // Remove one full character at the cursor position.
                let byte_start = self.char_to_byte(self.cursor);
                let byte_end = self.char_to_byte(self.cursor + 1);
                self.input.drain(byte_start..byte_end);
                self.refresh_slash_matches();
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.input.chars().count());
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Insert at the byte offset corresponding to the character
                // cursor so multi-byte CJK characters are never split.
                let byte_pos = self.char_to_byte(self.cursor);
                self.input.insert(byte_pos, c);
                self.cursor += 1;
                self.refresh_slash_matches();
            }
            _ => {}
        }

        self.refresh_file_matches().await;
        Ok(())
    }

    /// Convert a character index in the input string to its byte offset,
    /// needed because `String::insert`/`drain` operate on byte positions while
    /// the cursor is tracked as a character count (so CJK input works).
    fn char_to_byte(&self, char_index: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_index)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len())
    }

    async fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Result<()> {
        let position = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if self.slash_popup_visible() && rect_contains(self.layout.slash_popup, position) {
                    self.focus = FocusPane::Input;
                    self.handle_slash_popup_click(mouse.row).await?;
                    return Ok(());
                }

                if self.file_popup_visible() && rect_contains(self.layout.slash_popup, position) {
                    self.focus = FocusPane::Input;
                    self.handle_file_popup_click(mouse.row).await?;
                    return Ok(());
                }

                if rect_contains(self.layout.input, position) {
                    self.focus = FocusPane::Input;
                    return Ok(());
                }

                if rect_contains(self.layout.conversation, position) {
                    self.focus = FocusPane::Conversation;
                    return Ok(());
                }

                if rect_contains(self.layout.right_panel, position) {
                    self.focus = FocusPane::RightPanel;
                }
            }
            MouseEventKind::ScrollUp => self.scroll_by_pointer(position, true),
            MouseEventKind::ScrollDown => self.scroll_by_pointer(position, false),
            _ => {}
        }

        Ok(())
    }

    async fn handle_slash_popup_click(&mut self, row: u16) -> Result<()> {
        if row <= self.layout.slash_popup.y {
            return Ok(());
        }

        let local_row = row.saturating_sub(self.layout.slash_popup.y + 1);
        // The popup is a virtual list: the clicked row maps to a global index
        // by adding the current scroll offset.
        let index = self.slash_scroll + usize::from(local_row);
        let _ = self.complete_slash_at_index(index);
        Ok(())
    }

    async fn handle_file_popup_click(&mut self, row: u16) -> Result<()> {
        if row <= self.layout.slash_popup.y {
            return Ok(());
        }

        let local_row = row.saturating_sub(self.layout.slash_popup.y + 1);
        let index = self.file_scroll + usize::from(local_row);
        let _ = self.complete_file_at_index(index);
        Ok(())
    }

    fn scroll_by_pointer(&mut self, position: (u16, u16), up: bool) {
        if rect_contains(self.layout.conversation, position) {
            self.focus = FocusPane::Conversation;
            if up {
                self.follow_latest = false;
                self.conversation_scroll = self.conversation_scroll.saturating_sub(1);
            } else {
                self.scroll_conversation_down(1);
            }
            return;
        }

        if rect_contains(self.layout.right_panel, position) {
            self.focus = FocusPane::RightPanel;
            if up {
                self.right_panel_scroll = self.right_panel_scroll.saturating_sub(1);
            } else {
                self.right_panel_scroll = self.right_panel_scroll.saturating_add(1);
            }
        }
    }

    fn scroll_up(&mut self) {
        match self.focus {
            FocusPane::Conversation => {
                self.follow_latest = false;
                self.conversation_scroll = self.conversation_scroll.saturating_sub(1);
            }
            FocusPane::RightPanel => {
                self.right_panel_scroll = self.right_panel_scroll.saturating_sub(1);
            }
            FocusPane::Input => {}
        }
    }

    fn scroll_down(&mut self) {
        match self.focus {
            FocusPane::Conversation => self.scroll_conversation_down(1),
            FocusPane::RightPanel => {
                self.right_panel_scroll = self.right_panel_scroll.saturating_add(1);
            }
            FocusPane::Input => {}
        }
    }

    fn page_up(&mut self) {
        match self.focus {
            FocusPane::Conversation => {
                self.follow_latest = false;
                self.conversation_scroll = self.conversation_scroll.saturating_sub(8);
            }
            FocusPane::RightPanel => {
                self.right_panel_scroll = self.right_panel_scroll.saturating_sub(8);
            }
            FocusPane::Input => {}
        }
    }

    fn page_down(&mut self) {
        match self.focus {
            FocusPane::Conversation => self.scroll_conversation_down(8),
            FocusPane::RightPanel => {
                self.right_panel_scroll = self.right_panel_scroll.saturating_add(8);
            }
            FocusPane::Input => {}
        }
    }

    /// Scroll the conversation down by `lines`, re-engaging follow-latest once
    /// we reach the bottom so new output keeps the view pinned.
    fn scroll_conversation_down(&mut self, lines: usize) {
        self.conversation_scroll += lines;
        if self.conversation_scroll >= self.conversation_max_scroll {
            self.conversation_scroll = self.conversation_max_scroll;
            self.follow_latest = true;
        }
    }

    /// Toggle the right-hand panel. When collapsing, move focus back to the
    /// input pane so the user isn't left navigating an invisible panel.
    pub(super) fn toggle_panel(&mut self) {
        self.panel_visible = !self.panel_visible;
        if !self.panel_visible && self.focus == FocusPane::RightPanel {
            self.focus = FocusPane::Input;
        }
    }

    fn insert_text(&mut self, text: &str) {
        let byte_pos = self.char_to_byte(self.cursor);
        self.input.insert_str(byte_pos, text);
        self.cursor += text.chars().count();
        self.refresh_slash_matches();
    }

    async fn submit_input(&mut self) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        let input = self.input.trim().to_string();
        if input.is_empty() {
            return Ok(());
        }

        self.input.clear();
        self.cursor = 0;
        self.refresh_slash_matches();
        self.clear_file_matches();

        if input.starts_with('/') {
            self.handle_command(&input).await?;
            return Ok(());
        }

        if input.starts_with('!') {
            self.start_shell_command(input).await?;
            return Ok(());
        }

        self.start_turn(input).await
    }

    pub(super) async fn start_turn(&mut self, original_input: String) -> Result<()> {
        self.start_turn_inner(original_input, true).await
    }

    pub(super) async fn replay_turn(&mut self, original_input: String) -> Result<()> {
        self.start_turn_inner(original_input, false).await
    }

    async fn start_turn_inner(&mut self, original_input: String, clear_redo: bool) -> Result<()> {
        let (turn_agent, cleaned_input) = extract_agent_mention(&original_input, &self.agents);
        let cleaned_input = cleaned_input.trim().to_string();
        if cleaned_input.is_empty() {
            self.push_system_message("Message is empty after removing @agent mention.");
            return Ok(());
        }

        let routed_agent = turn_agent.or_else(|| self.active_agent.clone());
        if clear_redo {
            self.redo_inputs.clear();
        }
        self.pending = true;
        self.push_user_message(&original_input);
        self.push_assistant_placeholder();

        let runtime = self.runtime.clone();
        let active_session = self.active_session.clone();
        let session_id = active_session.session_id().to_string();
        let active_skill = self
            .active_skill
            .as_deref()
            .and_then(|name| self.skills.iter().find(|skill| skill.name == name))
            .map(|skill| (skill.name.clone(), skill.content.clone()));
        let events_tx = self.events_tx.clone();

        let rt = runtime.clone();
        runtime
            .spawn_tracked(async move {
                let mut subscriber = active_session.agent.subscribe();
                let subscriber_tx = events_tx.clone();
                let subscriber_task = tokio::spawn(async move {
                    while let Ok(event) = subscriber.recv().await {
                        let terminal =
                            matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. });
                        if subscriber_tx.send(AppEvent::Agent(event)).await.is_err() {
                            break;
                        }
                        if terminal {
                            break;
                        }
                    }
                });

                let prompt = build_prompt(&rt, &cleaned_input, active_skill, routed_agent).await;
                let turn_result = async {
                    active_session.run_turn(&prompt).await?;
                    let _ = memory_writeback::run_writeback(
                        &rt.store,
                        &cleaned_input,
                        &session_id,
                        Some(&rt.embedding_service),
                        Some(&rt.router),
                    )
                    .await;
                    Ok(())
                }
                .await;

                let _ = subscriber_task.await;
                let _ = events_tx.send(AppEvent::TurnFinished(turn_result)).await;
            })
            .await;

        Ok(())
    }

    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TextDelta { delta } => {
                self.append_assistant_delta(&delta);
                self.scroll_to_latest();
            }
            AgentEvent::Reasoning { .. } => {
                // Reasoning text is surfaced as a transient activity ping for
                // now; a dedicated thinking pane can come later.
                self.push_activity("reasoning…".to_string());
            }
            AgentEvent::ToolStart { tool_name, .. } => {
                self.push_activity(format!("tool start: {tool_name}"));
            }
            AgentEvent::ToolEnd {
                tool_name, result, ..
            } => {
                self.push_activity(format!(
                    "tool end: {tool_name} -> {}",
                    super::support::truncate(&result.replace('\n', " "), 60)
                ));
            }
            AgentEvent::TurnStart { .. } => {
                self.push_activity("model turn start".to_string());
            }
            AgentEvent::Done { stop_reason, .. } => {
                self.finish_streaming_assistant();
                // The response is complete — let the user type again without
                // waiting for the full TurnFinished (which also runs memory
                // writeback). This avoids "A turn is already running" rejections
                // when the response is already visible.
                self.pending = false;
                self.push_activity(format!("done: {stop_reason}"));
            }
            AgentEvent::Error { message } => {
                self.finish_streaming_assistant();
                self.pending = false;
                self.push_system_message(&format!("Agent error: {message}"));
                self.push_activity(format!("error: {message}"));
            }
        }
    }

    fn apply_task_event(&mut self, event: TaskEvent) {
        match event {
            TaskEvent::Started(info) => {
                // Insert newest-first to match TaskBroker::snapshot ordering.
                self.tasks.insert(0, info);
                evict_tasks(&mut self.tasks);
            }
            TaskEvent::Progress { id, message } => {
                if let Some(entry) = self.tasks.iter_mut().find(|entry| entry.id == id) {
                    entry.progress = Some(message);
                }
            }
            TaskEvent::Finished { id, status, error } => {
                if let Some(entry) = self.tasks.iter_mut().find(|entry| entry.id == id) {
                    entry.status = status;
                    entry.error = error;
                    entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                }
                evict_tasks(&mut self.tasks);
            }
        }
    }

    fn apply_subagent_event(&mut self, event: SubAgentEvent) {
        match event {
            SubAgentEvent::Registered(info) => {
                self.sub_agents.insert(0, info);
                evict_sub_agents(&mut self.sub_agents);
            }
            SubAgentEvent::Status { id, status } => {
                if let Some(entry) = self.sub_agents.iter_mut().find(|entry| entry.id == id) {
                    entry.status = status;
                }
            }
            SubAgentEvent::Text { id, delta } => {
                if let Some(entry) = self.sub_agents.iter_mut().find(|entry| entry.id == id) {
                    let merged = match &entry.last_text {
                        Some(existing) => format!("{existing}{delta}"),
                        None => delta,
                    };
                    // Mirror the registry's tail-keeping behavior — cap at ~240 chars
                    // by character count to avoid unbounded growth in the TUI mirror.
                    entry.last_text = Some(truncate_tail(&merged, 240));
                }
            }
            SubAgentEvent::Finished { id, status, error } => {
                if let Some(entry) = self.sub_agents.iter_mut().find(|entry| entry.id == id) {
                    entry.status = status;
                    entry.error = error;
                    entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                }
                evict_sub_agents(&mut self.sub_agents);
            }
        }
    }

    pub(super) fn push_user_message(&mut self, body: &str) {
        self.push_entry(EntryRole::User, "You", body, false);
    }

    pub(super) fn push_assistant_placeholder(&mut self) {
        self.push_entry(EntryRole::Assistant, "Assistant", "", true);
    }

    pub(super) fn push_system_message(&mut self, body: &str) {
        self.push_entry(EntryRole::System, "System", body, false);
        self.scroll_to_latest();
    }

    fn push_entry(&mut self, role: EntryRole, title: &str, body: &str, streaming: bool) {
        self.transcript.push(super::state::TranscriptEntry {
            role,
            title: title.to_string(),
            body: body.to_string(),
            streaming,
        });
        trim_vec(&mut self.transcript, MAX_TRANSCRIPT_ENTRIES);
    }

    fn append_assistant_delta(&mut self, delta: &str) {
        match self.transcript.last_mut() {
            Some(entry) if entry.role == EntryRole::Assistant && entry.streaming => {
                entry.body.push_str(delta);
            }
            _ => self.push_entry(EntryRole::Assistant, "Assistant", delta, true),
        }
    }

    pub(super) fn finish_streaming_assistant(&mut self) {
        if let Some(entry) = self.transcript.last_mut() {
            if entry.role == EntryRole::Assistant {
                entry.streaming = false;
            }
        }
    }

    fn push_activity(&mut self, item: String) {
        self.activity.push(item);
        trim_vec(&mut self.activity, MAX_ACTIVITY_ENTRIES);
    }

    fn scroll_to_latest(&mut self) {
        // Pin the view to the bottom on the next draw. We don't compute the
        // exact offset here — draw_conversation clamps to max_scroll when
        // follow_latest is set. This replaces the old `u16::MAX / 2` hack that
        // made manual scrolling impossible.
        self.follow_latest = true;
    }
}

/// Drop oldest finished tasks when the mirror exceeds `MAX_TASKS_ENTRIES`.
/// Running tasks are never evicted.
fn evict_tasks(entries: &mut Vec<crate::runtime::task_broker::TaskInfo>) {
    while entries.len() > MAX_TASKS_ENTRIES {
        let position = entries
            .iter()
            .rposition(|entry| !matches!(entry.status, TaskStatus::Running));
        match position {
            Some(idx) => {
                entries.remove(idx);
            }
            None => break,
        }
    }
}

/// Same as `evict_tasks` but for the sub-agent mirror.
fn evict_sub_agents(entries: &mut Vec<crate::agent::subagent::SubAgentInfo>) {
    while entries.len() > MAX_SUB_AGENTS_ENTRIES {
        let position = entries.iter().rposition(|entry| {
            matches!(
                entry.status,
                SubAgentStatus::Done | SubAgentStatus::Failed | SubAgentStatus::Aborted
            )
        });
        match position {
            Some(idx) => {
                entries.remove(idx);
            }
            None => break,
        }
    }
}

fn truncate_tail(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let skip = s.chars().count() - max;
    s.chars().skip(skip).collect()
}
