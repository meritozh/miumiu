use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use tokio::sync::mpsc;

use crate::agent::subagent::{SubAgentEvent, SubAgentStatus};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonBootstrap, DaemonEventPayload};
use crate::memory::paths::RuntimePaths;
use crate::runtime::conversation::{
    ConversationEvent, ConversationItemContent, ConversationProjection, ConversationStatus,
    ConversationTurnRecord, NoticeLevel,
};
use crate::runtime::task_broker::{TaskEvent, TaskStatus};

use super::commands::build_file_reference_prefix;
use super::slash::SlashRegistry;
use super::state::{
    AppEvent, ChatTuiApp, DetailOverlay, FocusPane, TuiTerminal, CONFIRMATION_WINDOW,
    EVENT_POLL_TIMEOUT, MAX_ACTIVITY_ENTRIES, MAX_INPUT_HISTORY_ENTRIES, MAX_SUB_AGENTS_ENTRIES,
    MAX_TASKS_ENTRIES,
};
use super::support::{
    extract_agent_mention, load_agents, load_skill_entries, rect_contains, restore_terminal,
    setup_terminal, trim_vec,
};
use super::timeline::{build_timeline, notice_turn, TimelineBlockKind};

pub(crate) async fn run(paths: RuntimePaths) -> Result<()> {
    let daemon = Arc::new(DaemonClient::connect_or_start(&paths).await?);
    let bootstrap = daemon.bootstrap().await?;
    let mut app = ChatTuiApp::new(daemon, bootstrap, paths);
    app.restore_initial_session().await;
    app.run().await
}

impl ChatTuiApp {
    pub(crate) fn new(
        daemon: Arc<DaemonClient>,
        bootstrap: DaemonBootstrap,
        paths: RuntimePaths,
    ) -> Self {
        let (events_tx, events_rx) = mpsc::channel(256);
        let skills = load_skill_entries(&bootstrap.skills);
        let agents = load_agents(Path::new(&paths.agents_dir));
        let slash_registry = SlashRegistry::new().register_defaults(&skills);
        let providers = bootstrap
            .providers
            .iter()
            .map(|p| super::state::ProviderSummary {
                id: p.id,
                key_source: p.key_source.clone(),
                enabled: p.enabled,
                model_count: p.model_count,
            })
            .collect();
        let active_session = bootstrap.default_session_id.clone();
        let known_sessions = std::iter::once(active_session.clone())
            .chain(
                bootstrap
                    .sessions
                    .iter()
                    .map(|session| session.session_id.clone()),
            )
            .collect();
        let mut app = Self {
            daemon,
            bundle_name: bootstrap.bundle_name,
            feature_snapshot: bootstrap.feature_snapshot,
            workspace_root: std::path::PathBuf::from(bootstrap.workspace_root),
            tools: bootstrap.tools,
            models: bootstrap.models,
            chat_route: bootstrap.chat_route,
            workflows: bootstrap.workflows,
            rhai_workflows: bootstrap.rhai_workflows,
            layout: Default::default(),
            events_tx,
            events_rx,
            runtime_subscriber: None,
            conversation: Vec::new(),
            activity: Vec::new(),
            tasks: bootstrap.tasks,
            sub_agents: bootstrap.sub_agents,
            providers,
            input: String::new(),
            cursor: 0,
            input_history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            conversation_scroll: 0,
            conversation_max_scroll: 0,
            right_panel_scroll: 0,
            follow_latest: true,
            panel_visible: false,
            focus: FocusPane::Input,
            active_session,
            session_conversations: std::collections::HashMap::new(),
            known_sessions,
            session_picker_open: false,
            session_picker_query: String::new(),
            session_picker_entries: Vec::new(),
            session_picker_matches: Vec::new(),
            session_picker_selected: 0,
            session_picker_scroll: 0,
            redo_inputs: Vec::new(),
            active_skill: None,
            active_agent: None,
            last_usage: None,
            thinking_visible: false,
            selected_block: None,
            expansion_overrides: std::collections::HashMap::new(),
            all_operational_expanded: false,
            selection_needs_reveal: false,
            conversation_hits: Vec::new(),
            conversation_block_layouts: Vec::new(),
            detail_overlay: None,
            pending: false,
            next_client_turn_id: 0,
            pending_turn_id: None,
            next_daemon_operation_id: 0,
            pending_daemon_operation_id: None,
            clear_armed_until: None,
            quit_armed_until: None,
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
            "Welcome to miumiu chat. Press Ctrl+P for commands or Ctrl+B for runtime details. Use `@agent` to route, `@path` to attach a file, and `!cmd` to run shell.",
        );
        app.refresh_slash_matches();
        #[cfg(not(test))]
        app.spawn_runtime_subscribers();
        app
    }

    /// Spawn long-lived subscribers that fan-in TaskBroker and SubAgentRegistry
    /// broadcast events into the same `AppEvent` channel the rest of the TUI
    /// uses. These live for the duration of the app; the per-turn `Agent`
    /// subscriber in `start_turn` is separate and terminates on `Done`/`Error`.
    pub(crate) fn spawn_runtime_subscribers(&mut self) {
        if let Some(subscriber) = self.runtime_subscriber.take() {
            subscriber.abort();
        }
        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let events_tx = self.events_tx.clone();
        let task = tokio::spawn(async move {
            loop {
                let mut events = match daemon.runtime_events(&session_id).await {
                    Ok(events) => events,
                    Err(error) => {
                        if events_tx
                            .send(AppEvent::DaemonUnavailable(error.to_string()))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        continue;
                    }
                };
                let (session, bootstrap) =
                    tokio::join!(daemon.session(&session_id), daemon.bootstrap());
                let initial = match (session, bootstrap) {
                    (Ok(session), Ok(bootstrap)) => AppEvent::RuntimeResync {
                        session,
                        tasks: bootstrap.tasks,
                        sub_agents: bootstrap.sub_agents,
                    },
                    (Err(error), _) | (_, Err(error)) => {
                        AppEvent::DaemonUnavailable(error.to_string())
                    }
                };
                if events_tx.send(initial).await.is_err() {
                    return;
                }
                while let Some(event) = events.recv().await {
                    let app_event = match event {
                        Ok(event) => match event.payload {
                            DaemonEventPayload::Conversation(event) => {
                                AppEvent::Conversation(event)
                            }
                            DaemonEventPayload::Task(event) => AppEvent::Task(event),
                            DaemonEventPayload::SubAgent(event) => AppEvent::SubAgent(event),
                            DaemonEventPayload::ResyncRequired => {
                                let (session, bootstrap) =
                                    tokio::join!(daemon.session(&session_id), daemon.bootstrap());
                                match (session, bootstrap) {
                                    (Ok(session), Ok(bootstrap)) => AppEvent::RuntimeResync {
                                        session,
                                        tasks: bootstrap.tasks,
                                        sub_agents: bootstrap.sub_agents,
                                    },
                                    (Err(error), _) | (_, Err(error)) => {
                                        AppEvent::DaemonUnavailable(error.to_string())
                                    }
                                }
                            }
                        },
                        Err(error) => AppEvent::DaemonUnavailable(error),
                    };
                    if events_tx.send(app_event).await.is_err() {
                        return;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
        self.runtime_subscriber = Some(task.abort_handle());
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

        terminal.draw(|frame| self.draw(frame))?;

        while !self.should_quit {
            let event = if let Some(deadline) = self.next_confirmation_deadline() {
                tokio::select! {
                    event = self.events_rx.recv() => event,
                    _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                        self.expire_confirmations(std::time::Instant::now());
                        terminal.draw(|frame| self.draw(frame))?;
                        continue;
                    }
                }
            } else {
                self.events_rx.recv().await
            };
            let Some(event) = event else { break };
            self.handle_app_event(event).await?;
            if !self.should_quit {
                terminal.draw(|frame| self.draw(frame))?;
            }
        }

        // Channel drop will cause the crossterm thread to exit on next send.
        drop(crossterm_thread);
        Ok(())
    }

    pub(crate) fn next_confirmation_deadline(&self) -> Option<std::time::Instant> {
        self.clear_armed_until
            .into_iter()
            .chain(self.quit_armed_until)
            .min()
    }

    pub(crate) fn expire_confirmations(&mut self, now: std::time::Instant) {
        if self
            .clear_armed_until
            .is_some_and(|deadline| deadline <= now)
        {
            self.clear_armed_until = None;
        }
        if self
            .quit_armed_until
            .is_some_and(|deadline| deadline <= now)
        {
            self.quit_armed_until = None;
        }
    }

    pub(crate) async fn handle_app_event(&mut self, event: AppEvent) -> Result<()> {
        match event {
            AppEvent::Conversation(event) => self.handle_conversation_event(event),
            AppEvent::Task(task_event) => self.apply_task_event(task_event),
            AppEvent::SubAgent(subagent_event) => self.apply_subagent_event(subagent_event),
            AppEvent::RuntimeResync {
                session,
                tasks,
                sub_agents,
            } => {
                if session.session_id == self.active_session {
                    self.conversation = session.conversations;
                    self.tools = session.tools;
                    self.tasks = tasks;
                    self.sub_agents = sub_agents;
                }
            }
            AppEvent::DaemonUnavailable(error) => {
                self.push_system_message(&format!("Daemon event stream unavailable: {error}"));
            }
            AppEvent::DaemonResult {
                operation_id,
                result,
            } => {
                if self.pending_daemon_operation_id == Some(operation_id) {
                    self.pending = false;
                    self.pending_daemon_operation_id = None;
                    match result {
                        Ok(message) if !message.is_empty() => self.push_system_message(&message),
                        Ok(_) => {}
                        Err(error) => {
                            self.push_system_message(&format!("Daemon command failed: {error}"))
                        }
                    }
                }
            }
            AppEvent::TurnFinished {
                client_turn_id,
                result,
            } => {
                if self.pending_turn_id == Some(client_turn_id) {
                    self.pending = false;
                    self.pending_turn_id = None;
                    if let Err(error) = result {
                        self.push_system_message(&format!("Turn failed: {error}"));
                    }
                }
            }
            AppEvent::Usage { session, usage } => {
                if session == self.active_session {
                    self.last_usage = Some(usage);
                }
            }
            AppEvent::Crossterm(ev) => match ev {
                CrosstermEvent::Key(key) => self.handle_key_event(key).await?,
                CrosstermEvent::Mouse(mouse) => {
                    self.clear_armed_until = None;
                    self.quit_armed_until = None;
                    self.handle_mouse_event(mouse).await?;
                }
                CrosstermEvent::Resize(_, _) => {}
                CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => {
                    self.clear_armed_until = None;
                    self.quit_armed_until = None;
                }
                CrosstermEvent::Paste(text) => {
                    self.clear_armed_until = None;
                    self.quit_armed_until = None;
                    if self.session_picker_open {
                        self.session_picker_query
                            .push_str(&text.replace(['\r', '\n'], " "));
                        self.refresh_session_picker_matches();
                    } else {
                        self.insert_text(&text);
                        self.refresh_file_matches().await;
                    }
                }
            },
        }
        Ok(())
    }

    async fn handle_key_event(&mut self, key: KeyEvent) -> Result<()> {
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }
        if key.kind == KeyEventKind::Repeat {
            return Ok(());
        }
        if ctrl_c && self.detail_overlay.is_some() {
            self.detail_overlay = None;
            return Ok(());
        }
        if ctrl_c && self.session_picker_open {
            self.close_session_picker();
            return Ok(());
        }
        if ctrl_c
            && self.focus == FocusPane::Input
            && (self.slash_popup_visible() || self.file_popup_visible())
        {
            self.slash_matches.clear();
            self.clear_file_matches();
            return Ok(());
        }
        if ctrl_c {
            if self.pending {
                self.handle_abort_command().await;
                self.quit_armed_until = None;
                return Ok(());
            }
            if !self.input.is_empty() {
                self.clear_armed_until = Some(std::time::Instant::now() + CONFIRMATION_WINDOW);
                self.quit_armed_until = None;
                return Ok(());
            }
            let now = std::time::Instant::now();
            self.quit_armed_until = Some(now + CONFIRMATION_WINDOW);
            return Ok(());
        }

        let now = std::time::Instant::now();
        if key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .quit_armed_until
                .is_some_and(|deadline| deadline >= now)
        {
            self.quit_armed_until = None;
            self.should_quit = true;
            return Ok(());
        }
        if key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self
                .clear_armed_until
                .is_some_and(|deadline| deadline >= now)
        {
            self.clear_input_draft();
            self.clear_armed_until = None;
            return Ok(());
        }

        self.quit_armed_until = None;
        if key.code != KeyCode::Esc {
            self.clear_armed_until = None;
        }

        if self.detail_overlay.is_some() {
            self.handle_detail_key(key);
            return Ok(());
        }

        if self.session_picker_open {
            if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
                self.close_session_picker();
            } else {
                self.handle_session_picker_key(key).await?;
                return Ok(());
            }
        }

        // Match the common terminal-agent convention: Ctrl+P opens the
        // command list, while Ctrl+B toggles the details sidebar.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
            self.focus = FocusPane::Input;
            if !self.input.trim_start().starts_with('/') {
                self.input = "/".to_string();
                self.cursor = 1;
            }
            self.refresh_slash_matches();
            self.clear_file_matches();
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('b') {
            self.toggle_panel();
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o') {
            self.all_operational_expanded = !self.all_operational_expanded;
            self.expansion_overrides.clear();
            self.selection_needs_reveal = true;
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('t') {
            self.thinking_visible = !self.thinking_visible;
            self.selection_needs_reveal = true;
            return Ok(());
        }

        match key.code {
            KeyCode::Tab => {
                let leaving_narrow_details =
                    self.focus == FocusPane::RightPanel && self.layout.conversation.width == 0;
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
                    } else if leaving_narrow_details {
                        self.panel_visible = false;
                    }
                }
            }
            KeyCode::Esc => {
                if self.focus == FocusPane::Input
                    && (self.slash_popup_visible() || self.file_popup_visible())
                {
                    self.slash_matches.clear();
                    self.clear_file_matches();
                    self.clear_armed_until = None;
                } else if self.pending {
                    self.handle_abort_command().await;
                    self.clear_armed_until = None;
                } else if self.focus != FocusPane::Input {
                    self.focus = FocusPane::Input;
                    self.clear_armed_until = None;
                } else if self.input.is_empty() {
                    self.clear_armed_until = None;
                } else {
                    let now = std::time::Instant::now();
                    self.clear_armed_until = Some(now + CONFIRMATION_WINDOW);
                }
            }
            KeyCode::Up => {
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    self.select_previous_slash();
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    self.select_previous_file();
                } else if self.focus == FocusPane::Input {
                    if !self.move_cursor_vertical(-1) {
                        self.history_previous();
                    }
                    self.refresh_file_matches().await;
                } else if self.focus == FocusPane::Conversation {
                    self.select_conversation_block(-1);
                } else {
                    self.scroll_up();
                }
            }
            KeyCode::Down => {
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    self.select_next_slash();
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    self.select_next_file();
                } else if self.focus == FocusPane::Input {
                    if !self.move_cursor_vertical(1) {
                        self.history_next();
                    }
                    self.refresh_file_matches().await;
                } else if self.focus == FocusPane::Conversation {
                    self.select_conversation_block(1);
                } else {
                    self.scroll_down();
                }
            }
            KeyCode::PageUp => self.page_up(),
            KeyCode::PageDown => self.page_down(),
            KeyCode::Enter | KeyCode::Char(' ') if self.focus == FocusPane::Conversation => {
                self.toggle_selected_block();
            }
            KeyCode::Char('d') if self.focus == FocusPane::Conversation => {
                self.open_selected_detail().await;
            }
            KeyCode::End if self.focus == FocusPane::Conversation => {
                self.follow_latest = true;
                self.select_last_conversation_block();
            }
            _ => {
                if self.focus == FocusPane::Input {
                    self.handle_input_key(key).await?;
                }
            }
        }

        Ok(())
    }

    pub(crate) fn clear_input_draft(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.reset_history_navigation();
        self.refresh_slash_matches();
        self.clear_file_matches();
    }

    async fn handle_session_picker_key(&mut self, key: KeyEvent) -> Result<()> {
        match key.code {
            KeyCode::Esc => self.close_session_picker(),
            KeyCode::Up => self.select_previous_session(),
            KeyCode::Down => self.select_next_session(),
            KeyCode::PageUp => {
                for _ in 0..5 {
                    self.select_previous_session();
                }
            }
            KeyCode::PageDown => {
                for _ in 0..5 {
                    self.select_next_session();
                }
            }
            KeyCode::Enter => self.activate_selected_session().await,
            KeyCode::Backspace => {
                self.session_picker_query.pop();
                self.refresh_session_picker_matches();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.session_picker_query.clear();
                self.refresh_session_picker_matches();
            }
            KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.session_picker_query.push(character);
                self.refresh_session_picker_matches();
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle_input_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
            self.detach_history_navigation();
            self.insert_text("\n");
            self.refresh_file_matches().await;
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => self.cursor = self.current_line_start(),
                KeyCode::Char('e') => self.cursor = self.current_line_end(),
                KeyCode::Char('w') => {
                    self.detach_history_navigation();
                    self.delete_previous_word();
                }
                KeyCode::Char('u') => {
                    self.detach_history_navigation();
                    self.delete_to_line_start();
                }
                KeyCode::Char('k') => {
                    self.detach_history_navigation();
                    self.delete_to_line_end();
                }
                KeyCode::Char('d') => {
                    self.detach_history_navigation();
                    self.delete_at_cursor();
                }
                _ => return Ok(()),
            }
            self.refresh_slash_matches();
            self.refresh_file_matches().await;
            return Ok(());
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Char('b') | KeyCode::Left => self.cursor = self.previous_word_start(),
                KeyCode::Char('f') | KeyCode::Right => self.cursor = self.next_word_end(),
                _ => return Ok(()),
            }
            return Ok(());
        }

        match key.code {
            KeyCode::Enter => {
                if self.model_popup_visible() {
                    if self.apply_selected_slash_completion() {
                        self.submit_input().await?;
                    }
                } else if self.should_complete_slash_on_enter() {
                    let _ = self.apply_selected_slash_completion();
                } else if self.file_popup_visible() && self.should_complete_file_on_enter() {
                    let _ = self.apply_selected_file_completion();
                } else {
                    self.submit_input().await?;
                }
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.detach_history_navigation();
                // cursor is a character index; remove one full character
                // (which may span multiple UTF-8 bytes) before it.
                self.cursor -= 1;
                let byte_start = self.char_to_byte(self.cursor);
                let byte_end = self.char_to_byte(self.cursor + 1);
                self.input.drain(byte_start..byte_end);
                self.refresh_slash_matches();
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                self.detach_history_navigation();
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
                self.detach_history_navigation();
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

    fn current_line_start(&self) -> usize {
        self.input
            .chars()
            .take(self.cursor)
            .collect::<Vec<_>>()
            .iter()
            .rposition(|character| *character == '\n')
            .map_or(0, |index| index + 1)
    }

    fn current_line_end(&self) -> usize {
        let characters = self.input.chars().collect::<Vec<_>>();
        characters[self.cursor.min(characters.len())..]
            .iter()
            .position(|character| *character == '\n')
            .map_or(characters.len(), |offset| self.cursor + offset)
    }

    fn previous_word_start(&self) -> usize {
        let characters = self.input.chars().collect::<Vec<_>>();
        let mut cursor = self.cursor.min(characters.len());
        while cursor > 0 && characters[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        while cursor > 0 && !characters[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        cursor
    }

    fn next_word_end(&self) -> usize {
        let characters = self.input.chars().collect::<Vec<_>>();
        let mut cursor = self.cursor.min(characters.len());
        while cursor < characters.len() && !characters[cursor].is_whitespace() {
            cursor += 1;
        }
        while cursor < characters.len() && characters[cursor].is_whitespace() {
            cursor += 1;
        }
        cursor
    }

    fn delete_char_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let byte_start = self.char_to_byte(start);
        let byte_end = self.char_to_byte(end);
        self.input.drain(byte_start..byte_end);
        self.cursor = start;
    }

    fn delete_previous_word(&mut self) {
        self.delete_char_range(self.previous_word_start(), self.cursor);
    }

    fn delete_to_line_start(&mut self) {
        self.delete_char_range(self.current_line_start(), self.cursor);
    }

    fn delete_to_line_end(&mut self) {
        let end = self.current_line_end();
        self.delete_char_range(self.cursor, end);
    }

    fn delete_at_cursor(&mut self) {
        let end = (self.cursor + 1).min(self.input.chars().count());
        self.delete_char_range(self.cursor, end);
    }

    fn move_cursor_vertical(&mut self, direction: i8) -> bool {
        let characters = self.input.chars().collect::<Vec<_>>();
        let cursor = self.cursor.min(characters.len());
        let line_start = characters[..cursor]
            .iter()
            .rposition(|character| *character == '\n')
            .map_or(0, |index| index + 1);
        let column = cursor - line_start;

        match direction {
            -1 if line_start > 0 => {
                let previous_end = line_start - 1;
                let previous_start = characters[..previous_end]
                    .iter()
                    .rposition(|character| *character == '\n')
                    .map_or(0, |index| index + 1);
                self.cursor =
                    previous_start + column.min(previous_end.saturating_sub(previous_start));
                true
            }
            1 => {
                let Some(line_end_offset) = characters[cursor..]
                    .iter()
                    .position(|character| *character == '\n')
                else {
                    return false;
                };
                let next_start = cursor + line_end_offset + 1;
                let next_end = characters[next_start..]
                    .iter()
                    .position(|character| *character == '\n')
                    .map_or(characters.len(), |offset| next_start + offset);
                self.cursor = next_start + column.min(next_end.saturating_sub(next_start));
                true
            }
            _ => false,
        }
    }

    fn record_input_history(&mut self, input: &str) {
        if self.input_history.last().is_some_and(|last| last == input) {
            return;
        }
        self.input_history.push(input.to_string());
        trim_vec(&mut self.input_history, MAX_INPUT_HISTORY_ENTRIES);
    }

    pub(crate) fn history_previous(&mut self) {
        if self.input_history.is_empty() {
            return;
        }
        let index = match self.history_index {
            Some(index) => index.saturating_sub(1),
            None => {
                self.history_draft = self.input.clone();
                self.input_history.len() - 1
            }
        };
        self.history_index = Some(index);
        self.input = self.input_history[index].clone();
        self.cursor = self.input.chars().count();
        self.refresh_slash_matches();
    }

    pub(crate) fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.input_history.len() {
            self.history_index = Some(index + 1);
            self.input = self.input_history[index + 1].clone();
        } else {
            self.history_index = None;
            self.input = std::mem::take(&mut self.history_draft);
        }
        self.cursor = self.input.chars().count();
        self.refresh_slash_matches();
    }

    fn detach_history_navigation(&mut self) {
        if self.history_index.is_some() {
            self.history_index = None;
            self.history_draft.clear();
        }
    }

    fn reset_history_navigation(&mut self) {
        self.history_index = None;
        self.history_draft.clear();
    }

    async fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Result<()> {
        let position = (mouse.column, mouse.row);
        if let Some(detail) = self.detail_overlay.as_mut() {
            match mouse.kind {
                MouseEventKind::ScrollUp => detail.scroll = detail.scroll.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    detail.scroll = (detail.scroll + 1).min(detail.max_scroll);
                }
                _ => {}
            }
            return Ok(());
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if self.session_picker_open => {
                if rect_contains(self.layout.session_popup, position) {
                    self.handle_session_picker_click(position).await;
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.slash_popup_visible() => {
                if rect_contains(self.layout.slash_popup, position) {
                    self.focus = FocusPane::Input;
                    self.handle_slash_popup_click(position).await?;
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.file_popup_visible() => {
                if rect_contains(self.layout.slash_popup, position) {
                    self.focus = FocusPane::Input;
                    self.handle_file_popup_click(position).await?;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if rect_contains(self.layout.input, position) {
                    self.focus = FocusPane::Input;
                    return Ok(());
                }

                if rect_contains(self.layout.conversation, position) {
                    self.focus = FocusPane::Conversation;
                    if let Some(hit) = self
                        .conversation_hits
                        .iter()
                        .find(|hit| hit.row == mouse.row)
                        .cloned()
                    {
                        self.selected_block = Some(hit.key);
                        self.follow_latest = false;
                        self.selection_needs_reveal = true;
                        self.toggle_selected_block();
                    }
                    return Ok(());
                }

                if rect_contains(self.layout.right_panel, position) {
                    self.focus = FocusPane::RightPanel;
                }
            }
            MouseEventKind::ScrollUp if !self.scroll_open_popup(position, true) => {
                self.scroll_by_pointer(position, true);
            }
            MouseEventKind::ScrollDown if !self.scroll_open_popup(position, false) => {
                self.scroll_by_pointer(position, false);
            }
            _ => {}
        }

        Ok(())
    }

    async fn handle_session_picker_click(&mut self, position: (u16, u16)) {
        if !popup_content_contains(self.layout.session_popup, position) {
            return;
        }
        let row = position.1;
        let local_row = row.saturating_sub(self.layout.session_popup.y + 1);
        let index = self.session_picker_scroll + usize::from(local_row / 2);
        if index < self.session_picker_matches.len() {
            self.session_picker_selected = index;
            self.activate_selected_session().await;
        }
    }

    async fn handle_slash_popup_click(&mut self, position: (u16, u16)) -> Result<()> {
        if !popup_content_contains(self.layout.slash_popup, position) {
            return Ok(());
        }

        let row = position.1;
        let local_row = row.saturating_sub(self.layout.slash_popup.y + 1);
        // The popup is a virtual list: the clicked row maps to a global index
        // by adding the current scroll offset.
        let index = self.slash_scroll + usize::from(local_row);
        let _ = self.complete_slash_at_index(index);
        Ok(())
    }

    async fn handle_file_popup_click(&mut self, position: (u16, u16)) -> Result<()> {
        if !popup_content_contains(self.layout.slash_popup, position) {
            return Ok(());
        }

        let row = position.1;
        let local_row = row.saturating_sub(self.layout.slash_popup.y + 1);
        let index = self.file_scroll + usize::from(local_row);
        let _ = self.complete_file_at_index(index);
        Ok(())
    }

    fn scroll_open_popup(&mut self, position: (u16, u16), up: bool) -> bool {
        if self.session_picker_open {
            if rect_contains(self.layout.session_popup, position) {
                if up {
                    self.select_previous_session();
                } else {
                    self.select_next_session();
                }
            }
            return true;
        }
        if self.slash_popup_visible() {
            if rect_contains(self.layout.slash_popup, position) {
                if up {
                    self.select_previous_slash();
                } else {
                    self.select_next_slash();
                }
            }
            return true;
        }
        if self.file_popup_visible() {
            if rect_contains(self.layout.slash_popup, position) {
                if up {
                    self.select_previous_file();
                } else {
                    self.select_next_file();
                }
            }
            return true;
        }
        false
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
    pub(crate) fn toggle_panel(&mut self) {
        self.panel_visible = !self.panel_visible;
        if !self.panel_visible && self.focus == FocusPane::RightPanel {
            self.focus = FocusPane::Input;
        }
    }

    fn insert_text(&mut self, text: &str) {
        self.detach_history_navigation();
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let byte_pos = self.char_to_byte(self.cursor);
        self.input.insert_str(byte_pos, &text);
        self.cursor += text.chars().count();
        self.refresh_slash_matches();
    }

    pub(crate) async fn submit_input(&mut self) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        let input = self.input.trim().to_string();
        if input.is_empty() {
            return Ok(());
        }

        self.record_input_history(&input);
        self.input.clear();
        self.cursor = 0;
        self.reset_history_navigation();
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

    pub(crate) async fn start_turn(&mut self, original_input: String) -> Result<()> {
        self.start_turn_inner(original_input, true).await
    }

    pub(crate) async fn replay_turn(&mut self, original_input: String) -> Result<()> {
        self.start_turn_inner(original_input, false).await
    }

    pub(crate) async fn start_turn_inner(
        &mut self,
        original_input: String,
        clear_redo: bool,
    ) -> Result<()> {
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
        self.last_usage = None;
        self.next_client_turn_id = self.next_client_turn_id.wrapping_add(1);
        let client_turn_id = self.next_client_turn_id;
        self.pending_turn_id = Some(client_turn_id);
        self.pending_daemon_operation_id = None;
        self.follow_latest = true;

        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let active_skill = self
            .active_skill
            .as_deref()
            .and_then(|name| self.skills.iter().find(|skill| skill.name == name))
            .map(|skill| (skill.name.clone(), skill.content.clone()));
        let file_prefix =
            build_file_reference_prefix(self.daemon.as_ref(), &session_id, &cleaned_input).await;
        let mut model_input = if file_prefix.is_empty() {
            cleaned_input
        } else {
            format!("{file_prefix}\n\n{cleaned_input}")
        };
        if let Some((name, content)) = active_skill {
            model_input = format!(
                "Apply the active skill `{name}` to this request.\n\n{content}\n\nUser request:\n{model_input}"
            );
        }
        if let Some(agent) = routed_agent {
            model_input =
                format!("Route this request to the configured agent `{agent}`.\n\n{model_input}");
        }
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let mut events = daemon
                    .chat_events_with_model_input(&session_id, &original_input, &model_input)
                    .await?;
                while let Some(event) = events.recv().await {
                    match event.map_err(anyhow::Error::msg)? {
                        crate::agent::types::AgentEvent::Done { .. } => break,
                        crate::agent::types::AgentEvent::Error { message } => {
                            anyhow::bail!(message)
                        }
                        crate::agent::types::AgentEvent::Progress { usage, .. } => {
                            let _ = events_tx
                                .send(AppEvent::Usage {
                                    session: session_id.clone(),
                                    usage,
                                })
                                .await;
                        }
                        _ => {}
                    }
                }
                anyhow::Ok(())
            }
            .await;
            let _ = events_tx
                .send(AppEvent::TurnFinished {
                    client_turn_id,
                    result,
                })
                .await;
        });

        Ok(())
    }

    pub(crate) fn handle_conversation_event(&mut self, event: ConversationEvent) {
        if event.session_id() != self.active_session.as_str() {
            let turns = self
                .session_conversations
                .entry(event.session_id().to_string())
                .or_default();
            apply_conversation_event(turns, &event);
            return;
        }

        match &event {
            ConversationEvent::ItemStarted { item, .. } => {
                if let ConversationItemContent::ToolCall { tool_name, .. } = &item.content {
                    self.push_activity(format!("tool start: {tool_name}"));
                }
            }
            ConversationEvent::ItemCompleted { item, .. } => {
                if let ConversationItemContent::ToolCall {
                    tool_name, summary, ..
                } = &item.content
                {
                    self.push_activity(format!(
                        "tool end: {tool_name} -> {}",
                        super::support::truncate(summary, 60)
                    ));
                }
            }
            ConversationEvent::TurnCompleted { status, error, .. } => {
                self.push_activity(match error {
                    Some(error) => format!("{}: {error}", status_label(*status)),
                    None => status_label(*status).to_string(),
                });
            }
            ConversationEvent::TurnStarted { .. } | ConversationEvent::ItemDelta { .. } => {}
        }

        apply_conversation_event(&mut self.conversation, &event);
        if self.follow_latest {
            self.select_last_conversation_block();
        }
    }

    fn apply_task_event(&mut self, event: TaskEvent) {
        match event {
            TaskEvent::Started(info) => {
                // Insert newest-first to match TaskBroker::snapshot ordering.
                self.tasks.retain(|entry| entry.id != info.id);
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
                    entry.progress = None;
                    entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                }
                evict_tasks(&mut self.tasks);
            }
        }
    }

    fn apply_subagent_event(&mut self, event: SubAgentEvent) {
        match event {
            SubAgentEvent::Registered(info) => {
                self.sub_agents.retain(|entry| entry.id != info.id);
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

    pub(crate) fn push_system_message(&mut self, body: &str) {
        let session_id = self.active_session.as_str().to_string();
        self.conversation
            .push(notice_turn(&session_id, body, NoticeLevel::Info));
        self.follow_latest = true;
        self.select_last_conversation_block();
    }

    pub(crate) fn finish_streaming_assistant(&mut self) {
        let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
        if let Some(turn) = self
            .conversation
            .iter_mut()
            .rev()
            .find(|turn| turn.status == ConversationStatus::Running)
        {
            turn.status = ConversationStatus::Cancelled;
            turn.completed_at_ts = Some(now);
            turn.error = Some("abort requested".to_string());
            for item in &mut turn.items {
                if item.status == ConversationStatus::Running {
                    item.status = ConversationStatus::Cancelled;
                    item.completed_at_ts = Some(now);
                }
            }
        }
    }

    pub(crate) fn select_conversation_block(&mut self, direction: i8) {
        let blocks = build_timeline(&self.conversation);
        if blocks.is_empty() {
            self.selected_block = None;
            return;
        }
        let current = self
            .selected_block
            .as_ref()
            .and_then(|selected| blocks.iter().position(|block| block.key == *selected))
            .unwrap_or(blocks.len() - 1);
        let next = if direction < 0 {
            current.saturating_sub(1)
        } else {
            (current + 1).min(blocks.len() - 1)
        };
        self.selected_block = Some(blocks[next].key.clone());
        self.follow_latest = false;
        self.selection_needs_reveal = true;
    }

    fn select_last_conversation_block(&mut self) {
        self.selected_block = build_timeline(&self.conversation)
            .last()
            .map(|block| block.key.clone());
        self.selection_needs_reveal = true;
    }

    pub(crate) fn toggle_selected_block(&mut self) {
        let Some(selected) = self.selected_block.clone() else {
            return;
        };
        let Some(block) = build_timeline(&self.conversation)
            .into_iter()
            .find(|block| block.key == selected)
        else {
            return;
        };
        if !block.is_collapsible() || block.status != ConversationStatus::Completed {
            return;
        }
        let expanded = block.expanded(
            &self.expansion_overrides,
            self.all_operational_expanded,
            self.thinking_visible,
        );
        self.expansion_overrides.insert(selected, !expanded);
        self.follow_latest = false;
        self.selection_needs_reveal = true;
    }

    pub(crate) async fn open_selected_detail(&mut self) {
        let Some(selected) = self.selected_block.clone() else {
            return;
        };
        let Some(block) = build_timeline(&self.conversation)
            .into_iter()
            .find(|block| block.key == selected)
        else {
            return;
        };

        let title = block.summary();
        let body = match block.kind {
            TimelineBlockKind::Message { text, .. }
            | TimelineBlockKind::Notice { text, .. }
            | TimelineBlockKind::TurnError { text } => text,
            TimelineBlockKind::Command {
                command,
                output,
                exit_code,
            } => format!(
                "## Command\n\n`{command}`\n\nExit code: `{}`\n\n```text\n{output}\n```",
                exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                output = neutralize_markdown_fence(&output),
            ),
            TimelineBlockKind::Workflow { name, output } => format!(
                "## Workflow\n\n`{name}`\n\n```json\n{}\n```",
                neutralize_markdown_fence(
                    &serde_json::to_string_pretty(&output).unwrap_or_else(|_| output.to_string())
                )
            ),
            TimelineBlockKind::Activity { items } => {
                let mut sections = Vec::new();
                for item in items {
                    match item.content {
                        ConversationItemContent::Reasoning { text } => {
                            sections.push(format!("## Reasoning\n\n{text}"));
                        }
                        ConversationItemContent::ToolCall {
                            tool_call_id,
                            tool_name,
                            summary,
                            ..
                        } => {
                            let detail = match self.daemon.tool_call(&tool_call_id).await {
                                Ok(call) => {
                                    let arguments = pretty_json_or_text(
                                        call.arguments_json.as_deref().unwrap_or("null"),
                                    );
                                    let result = pretty_json_or_text(
                                        call.result_json.as_deref().unwrap_or("null"),
                                    );
                                    let error = call
                                        .error
                                        .map(|error| format!("\n\nError: {error}"))
                                        .unwrap_or_default();
                                    format!(
                                        "## Tool: {tool_name}\n\n{summary}\n\n### Arguments\n\n```json\n{arguments}\n```\n\n### Result\n\n```json\n{result}\n```{error}",
                                        arguments = neutralize_markdown_fence(&arguments),
                                        result = neutralize_markdown_fence(&result),
                                    )
                                }
                                Err(error) => format!(
                                    "## Tool: {tool_name}\n\n{summary}\n\nCould not load `{tool_call_id}`: {error}"
                                ),
                            };
                            sections.push(detail);
                        }
                        _ => {}
                    }
                }
                sections.join("\n\n")
            }
        };

        self.detail_overlay = Some(DetailOverlay {
            title,
            body,
            scroll: 0,
            max_scroll: 0,
        });
    }

    fn handle_detail_key(&mut self, key: KeyEvent) {
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('d')) {
            self.detail_overlay = None;
            return;
        }
        let Some(detail) = self.detail_overlay.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Up => detail.scroll = detail.scroll.saturating_sub(1),
            KeyCode::Down => detail.scroll = (detail.scroll + 1).min(detail.max_scroll),
            KeyCode::PageUp => detail.scroll = detail.scroll.saturating_sub(8),
            KeyCode::PageDown => detail.scroll = (detail.scroll + 8).min(detail.max_scroll),
            KeyCode::Home => detail.scroll = 0,
            KeyCode::End => detail.scroll = detail.max_scroll,
            _ => {}
        }
    }

    fn push_activity(&mut self, item: String) {
        self.activity.push(item);
        trim_vec(&mut self.activity, MAX_ACTIVITY_ENTRIES);
    }
}

#[cfg(feature = "desktop")]
impl ChatTuiApp {
    /// Dismiss the innermost overlay, abort work, or arm draft-clear.
    /// Mirrors the TUI Esc ladder without depending on crossterm key events.
    pub(crate) async fn handle_escape(&mut self) {
        if self.detail_overlay.is_some() {
            self.detail_overlay = None;
            return;
        }
        if self.session_picker_open {
            self.close_session_picker();
            return;
        }
        if self.focus == FocusPane::Input
            && (self.slash_popup_visible() || self.file_popup_visible())
        {
            self.slash_matches.clear();
            self.clear_file_matches();
            self.clear_armed_until = None;
            return;
        }
        if self.pending {
            self.handle_abort_command().await;
            self.clear_armed_until = None;
            return;
        }
        if self.focus != FocusPane::Input {
            self.focus = FocusPane::Input;
            self.clear_armed_until = None;
            return;
        }
        if self.input.is_empty() {
            self.clear_armed_until = None;
        } else {
            self.clear_armed_until = Some(std::time::Instant::now() + CONFIRMATION_WINDOW);
        }
    }

    /// Interrupt ladder matching TUI Ctrl+C.
    pub(crate) async fn handle_interrupt(&mut self) {
        if self.detail_overlay.is_some() {
            self.detail_overlay = None;
            return;
        }
        if self.session_picker_open {
            self.close_session_picker();
            return;
        }
        if self.focus == FocusPane::Input
            && (self.slash_popup_visible() || self.file_popup_visible())
        {
            self.slash_matches.clear();
            self.clear_file_matches();
            return;
        }
        if self.pending {
            self.handle_abort_command().await;
            self.quit_armed_until = None;
            return;
        }
        if !self.input.is_empty() {
            self.clear_armed_until = Some(std::time::Instant::now() + CONFIRMATION_WINDOW);
            self.quit_armed_until = None;
            return;
        }
        self.quit_armed_until = Some(std::time::Instant::now() + CONFIRMATION_WINDOW);
    }

    /// Confirm a previously armed quit or draft-clear. Returns true if the
    /// application should exit.
    pub(crate) fn confirm_armed(&mut self) -> bool {
        let now = std::time::Instant::now();
        if self
            .quit_armed_until
            .is_some_and(|deadline| deadline >= now)
        {
            self.quit_armed_until = None;
            self.should_quit = true;
            return true;
        }
        if self
            .clear_armed_until
            .is_some_and(|deadline| deadline >= now)
        {
            self.clear_input_draft();
            self.clear_armed_until = None;
        }
        false
    }

    pub(crate) fn disarm_confirmations(&mut self) {
        self.quit_armed_until = None;
        self.clear_armed_until = None;
    }

    pub(crate) fn toggle_thinking(&mut self) {
        self.thinking_visible = !self.thinking_visible;
        let state = if self.thinking_visible {
            "shown"
        } else {
            "hidden"
        };
        self.push_system_message(&format!("Reasoning blocks are now {state}."));
    }

    pub(crate) fn toggle_operations(&mut self) {
        self.all_operational_expanded = !self.all_operational_expanded;
    }

    pub(crate) fn close_detail(&mut self) {
        self.detail_overlay = None;
    }

    pub(crate) fn scroll_detail(&mut self, delta: i32) {
        let Some(detail) = self.detail_overlay.as_mut() else {
            return;
        };
        if delta < 0 {
            detail.scroll = detail.scroll.saturating_sub((-delta) as usize);
        } else {
            detail.scroll = (detail.scroll + delta as usize).min(detail.max_scroll);
        }
    }

    pub(crate) fn toggle_block(&mut self, key: &str) {
        self.selected_block = Some(key.to_string());
        self.toggle_selected_block();
    }

    pub(crate) async fn inspect_block(&mut self, key: &str) {
        self.selected_block = Some(key.to_string());
        self.open_selected_detail().await;
    }

    pub(crate) fn set_composer_text(&mut self, text: String, cursor: usize) {
        self.input = text;
        self.cursor = cursor.min(self.input.chars().count());
        self.refresh_slash_matches();
    }
}

fn apply_conversation_event(
    turns: &mut Vec<ConversationTurnRecord>,
    event: &ConversationEvent,
) -> bool {
    if let ConversationEvent::TurnStarted { turn, .. } = event {
        replace_turn(turns, turn.clone());
        return true;
    }
    let Some(index) = turns.iter().position(|turn| turn.run_id == event.run_id()) else {
        return false;
    };
    let mut projection = ConversationProjection::new(turns[index].clone());
    if !projection.apply(event) {
        return false;
    }
    turns[index] = projection.turn().clone();
    true
}

fn replace_turn(turns: &mut Vec<ConversationTurnRecord>, turn: ConversationTurnRecord) {
    if let Some(existing) = turns
        .iter_mut()
        .find(|existing| existing.run_id == turn.run_id)
    {
        if turn.items.len() >= existing.items.len() || turn.status != ConversationStatus::Running {
            *existing = turn;
        }
    } else {
        turns.push(turn);
        turns.sort_by_key(|turn| turn.started_at_ts);
    }
}

fn status_label(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Running => "running",
        ConversationStatus::Completed => "completed",
        ConversationStatus::Failed => "failed",
        ConversationStatus::Cancelled => "cancelled",
        ConversationStatus::Interrupted => "interrupted",
    }
}

fn pretty_json_or_text(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| text.to_string())
}

fn neutralize_markdown_fence(text: &str) -> String {
    text.replace("```", "`` `")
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

#[cfg(test)]
pub(crate) fn tool_result_summary(
    tool_name: &str,
    result: &str,
    success: bool,
    error: Option<&str>,
) -> String {
    if !success {
        let detail = error
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("tool failed");
        return format!("failed: {}", super::support::truncate(detail, 160));
    }

    if let Ok(value) = serde_json::from_str::<serde_json::Value>(result) {
        let detail = match tool_name {
            "shell" => shell_tool_summary(&value),
            "web_fetch" => web_fetch_summary(&value),
            "web_search" => web_search_summary(&value),
            "read" => value["file_size_bytes"]
                .as_u64()
                .map(|bytes| format!("{bytes} bytes")),
            "glob" => value["files"]
                .as_array()
                .map(|files| format!("{} files", files.len())),
            "grep" => value["matches"]
                .as_array()
                .map(|matches| format!("{} matches", matches.len())),
            _ => None,
        };
        if let Some(detail) = detail {
            return format!("completed: {}", super::support::truncate(&detail, 160));
        }
        if value == serde_json::json!({"ok": true}) {
            return "completed".to_string();
        }
    }

    let compact = result.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        "completed".to_string()
    } else {
        format!("completed: {}", super::support::truncate(&compact, 160))
    }
}

#[cfg(test)]
fn shell_tool_summary(value: &serde_json::Value) -> Option<String> {
    let exit = value["exit_code"]
        .as_i64()
        .map(|code| code.to_string())
        .unwrap_or_else(|| "signal".to_string());
    let output = value["stdout"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            value["stderr"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
        });
    Some(match output {
        Some(output) => format!("exit {exit} | {}", one_line(output)),
        None => format!("exit {exit}"),
    })
}

#[cfg(test)]
fn web_fetch_summary(value: &serde_json::Value) -> Option<String> {
    let status = value["status"].as_u64()?;
    let url = value["url"].as_str()?;
    let content_type = value["content_type"]
        .as_str()
        .and_then(|value| value.split(';').next())
        .unwrap_or("text");
    Some(format!("{status} {url} | {content_type}"))
}

#[cfg(test)]
fn web_search_summary(value: &serde_json::Value) -> Option<String> {
    let results = value["results"].as_array()?;
    let titles = results
        .iter()
        .filter_map(|result| result["title"].as_str())
        .take(2)
        .collect::<Vec<_>>()
        .join(" | ");
    let query = value["query"].as_str().unwrap_or_default();
    let mut summary = format!("{} results for \"{query}\"", results.len());
    if !titles.is_empty() {
        summary.push_str(" | ");
        summary.push_str(&titles);
    }
    Some(summary)
}

#[cfg(test)]
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn popup_content_contains(rect: ratatui::layout::Rect, position: (u16, u16)) -> bool {
    let (x, y) = position;
    rect.width > 2
        && rect.height > 2
        && x > rect.x
        && x < rect.right().saturating_sub(1)
        && y > rect.y
        && y < rect.bottom().saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::{
        Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
        MouseEvent, MouseEventKind,
    };

    use super::{
        apply_conversation_event, popup_content_contains, replace_turn, tool_result_summary,
        ChatTuiApp, DetailOverlay,
    };
    use crate::memory::paths::RuntimePaths;
    use crate::runtime::chat_runtime::Runtime;
    use crate::runtime::conversation::{
        ConversationEvent, ConversationItemContent, ConversationItemRecord, ConversationStatus,
        ConversationTurnRecord,
    };
    use crate::runtime::run::RunKind;

    #[test]
    fn tool_result_summary_is_compact_and_status_first() {
        assert_eq!(tool_result_summary("unknown", "", true, None), "completed");
        assert_eq!(
            tool_result_summary("unknown", "line one\nline two", true, None),
            "completed: line one line two"
        );
        assert_eq!(
            tool_result_summary("shell", "", false, Some("permission denied")),
            "failed: permission denied"
        );
    }

    #[test]
    fn tool_result_summary_extracts_structured_web_and_shell_details() {
        assert_eq!(
            tool_result_summary(
                "shell",
                r#"{"exit_code":0,"stdout":"tool-ok\n","stderr":""}"#,
                true,
                None,
            ),
            "completed: exit 0 | tool-ok"
        );
        assert_eq!(
            tool_result_summary(
                "web_fetch",
                r#"{"status":200,"url":"https://example.com/","content_type":"text/html; charset=UTF-8","content":"large"}"#,
                true,
                None,
            ),
            "completed: 200 https://example.com/ | text/html"
        );
        assert_eq!(
            tool_result_summary(
                "web_search",
                r#"{"query":"Rust","results":[{"title":"Rust Language"},{"title":"Rust Book"}]}"#,
                true,
                None,
            ),
            "completed: 2 results for \"Rust\" | Rust Language | Rust Book"
        );
    }

    #[test]
    fn broadcast_resync_replaces_partial_turn_with_durable_snapshot() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut turns = vec![turn];
        let item = ConversationItemRecord {
            source: None,
            item_id: "answer".to_string(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Running,
            started_at_ts: 1,
            completed_at_ts: None,
            content: ConversationItemContent::AssistantMessage {
                text: String::new(),
            },
        };
        assert!(apply_conversation_event(
            &mut turns,
            &ConversationEvent::ItemStarted {
                session_id: "session".to_string(),
                run_id: "run".to_string(),
                item,
            },
        ));
        assert!(apply_conversation_event(
            &mut turns,
            &ConversationEvent::ItemDelta {
                session_id: "session".to_string(),
                run_id: "run".to_string(),
                item_id: "answer".to_string(),
                revision: 2,
                delta: "partial".to_string(),
            },
        ));

        let mut snapshot = turns[0].clone();
        snapshot.status = ConversationStatus::Completed;
        snapshot.completed_at_ts = Some(3);
        snapshot.items[1].revision = 4;
        snapshot.items[1].status = ConversationStatus::Completed;
        snapshot.items[1].completed_at_ts = Some(3);
        snapshot.items[1].content = ConversationItemContent::AssistantMessage {
            text: "complete durable answer".to_string(),
        };
        replace_turn(&mut turns, snapshot);

        assert_eq!(turns[0].status, ConversationStatus::Completed);
        assert!(matches!(
            &turns[0].items[1].content,
            ConversationItemContent::AssistantMessage { text }
                if text == "complete durable answer"
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctrl_c_never_aborts_and_quits_in_one_gesture() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.pending = true;
        app.input = "keep this draft".to_string();
        app.cursor = app.input.chars().count();

        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(!app.should_quit);
        assert_eq!(app.input, "keep this draft");
        assert!(app.quit_armed_until.is_none());

        app.pending = false;
        app.input.clear();
        app.cursor = 0;
        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Release,
        ))
        .await
        .unwrap();
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(!app.should_quit);
        assert!(app.quit_armed_until.is_some());

        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        ))
        .await
        .unwrap();
        assert!(!app.should_quit);

        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(!app.should_quit);
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .await
            .unwrap();
        assert!(!app.should_quit);
        assert!(app.quit_armed_until.is_none());
        assert_eq!(app.input, "\n");

        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.input, "\n");
        assert!(app.clear_armed_until.is_some());
        assert!(app.quit_armed_until.is_none());
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.input.is_empty());
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.quit_armed_until.is_some());
        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
        .await
        .unwrap();
        assert!(!app.should_quit);
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.should_quit);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escape_and_ctrl_c_dismiss_inner_surfaces_before_work() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.pending = true;
        app.session_picker_open = true;

        app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(!app.session_picker_open);
        assert!(app.pending);

        app.detail_overlay = Some(DetailOverlay {
            title: "detail".to_string(),
            body: "body".to_string(),
            scroll: 1,
            max_scroll: 3,
        });
        app.layout.conversation = ratatui::layout::Rect::new(0, 0, 20, 10);
        app.conversation_scroll = 4;
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
        .await
        .unwrap();
        assert_eq!(
            app.detail_overlay.as_ref().map(|detail| detail.scroll),
            Some(2)
        );
        assert_eq!(app.conversation_scroll, 4);
        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
        .await
        .unwrap();
        assert_eq!(app.focus, super::FocusPane::Input);
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.detail_overlay.is_none());
        assert!(app.pending);
        assert!(!app.should_quit);

        app.pending = false;
        app.input = "/".to_string();
        app.cursor = app.input.chars().count();
        app.refresh_slash_matches();
        app.layout.slash_popup = ratatui::layout::Rect::new(0, 0, 24, 6);
        app.conversation_scroll = 4;
        let selected = app.slash_selected;
        assert!(app.scroll_open_popup((1, 1), false));
        assert_ne!(app.slash_selected, selected);
        assert_eq!(app.conversation_scroll, 4);
        let selected = app.slash_selected;
        assert!(app.scroll_open_popup((40, 8), false));
        assert_eq!(app.slash_selected, selected);
        assert_eq!(app.conversation_scroll, 4);

        app.input = "/he".to_string();
        app.cursor = app.input.chars().count();
        app.refresh_slash_matches();
        assert!(app.slash_popup_visible());

        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
            KeyEventKind::Release,
        ))
        .await
        .unwrap();
        app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.input, "/he");
        assert!(!app.slash_popup_visible());
        assert!(app.clear_armed_until.is_none());

        app.refresh_slash_matches();
        assert!(app.slash_popup_visible());
        app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input, "/he");
        assert!(!app.slash_popup_visible());
        assert!(app.clear_armed_until.is_none());

        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
        .await
        .unwrap();
        app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input, "/he");
        let deadline = app.clear_armed_until.expect("clear should be armed");

        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
        .await
        .unwrap();
        assert_eq!(app.input, "/he");

        app.expire_confirmations(deadline);
        assert!(app.clear_armed_until.is_none());

        app.handle_key_event(KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ))
        .await
        .unwrap();
        app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .await
            .unwrap();
        assert_eq!(app.input, "/he\n");

        app.input = "/he".to_string();
        app.cursor = app.input.chars().count();
        app.clear_armed_until = Some(std::time::Instant::now() + super::CONFIRMATION_WINDOW);
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.input.is_empty());
        assert_eq!(app.cursor, 0);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn legacy_press_repeat_cannot_erase_a_preserved_draft() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.pending = true;
        app.input = "/he".to_string();
        app.cursor = app.input.chars().count();
        app.refresh_slash_matches();

        // Legacy Unix terminals can report a held key as repeated Press
        // events. Each repeat may peel one UI layer, but clearing still needs
        // the distinct Enter confirmation gesture.
        for _ in 0..6 {
            app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
                .await
                .unwrap();
        }

        assert!(app.pending);
        assert_eq!(app.input, "/he");
        assert!(app.clear_armed_until.is_none());
        assert!(!app.should_quit);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_turn_completion_cannot_clear_the_current_pending_turn() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.pending = true;
        app.pending_turn_id = Some(2);

        app.handle_app_event(super::super::state::AppEvent::TurnFinished {
            client_turn_id: 1,
            result: Ok(()),
        })
        .await
        .unwrap();
        assert!(app.pending);
        assert_eq!(app.pending_turn_id, Some(2));

        app.handle_app_event(super::super::state::AppEvent::TurnFinished {
            client_turn_id: 2,
            result: Ok(()),
        })
        .await
        .unwrap();
        assert!(!app.pending);
        assert_eq!(app.pending_turn_id, None);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_daemon_result_cannot_clear_the_current_operation() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.pending = true;
        app.pending_daemon_operation_id = Some(2);

        app.handle_app_event(super::super::state::AppEvent::DaemonResult {
            operation_id: 1,
            result: Ok("old".to_string()),
        })
        .await
        .unwrap();
        assert!(app.pending);
        assert_eq!(app.pending_daemon_operation_id, Some(2));

        app.handle_app_event(super::super::state::AppEvent::DaemonResult {
            operation_id: 2,
            result: Ok("current".to_string()),
        })
        .await
        .unwrap();
        assert!(!app.pending);
        assert_eq!(app.pending_daemon_operation_id, None);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paste_cancels_stale_confirmation() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.input = "draft".to_string();
        app.cursor = app.input.chars().count();
        app.clear_armed_until = Some(std::time::Instant::now() + super::CONFIRMATION_WINDOW);
        app.quit_armed_until = Some(std::time::Instant::now() + super::CONFIRMATION_WINDOW);

        app.handle_app_event(super::AppEvent::Crossterm(CrosstermEvent::Paste(
            " pasted".to_string(),
        )))
        .await
        .unwrap();

        assert_eq!(app.input, "draft pasted");
        assert!(app.clear_armed_until.is_none());
        assert!(app.quit_armed_until.is_none());

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[test]
    fn popup_hit_testing_excludes_every_border() {
        let popup = ratatui::layout::Rect::new(10, 5, 12, 6);
        assert!(popup_content_contains(popup, (11, 6)));
        assert!(!popup_content_contains(popup, (10, 6)));
        assert!(!popup_content_contains(popup, (21, 6)));
        assert!(!popup_content_contains(popup, (11, 5)));
        assert!(!popup_content_contains(popup, (11, 10)));
    }

    async fn test_app() -> (tempfile::TempDir, Arc<Runtime>, ChatTuiApp) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_string_pretty(&serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "stub-model" },
                        "memory_dream": { "provider": "openrouter", "model": "stub-model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "stub-model" },
                        "general": { "provider": "openrouter", "model": "stub-model" }
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::default()
            }))
            .unwrap(),
        )
        .unwrap();
        let runtime = Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let bootstrap = crate::daemon::protocol::bootstrap_for_test(&runtime).await;
        let daemon = Arc::new(crate::daemon::client::DaemonClient::disconnected_for_test());
        let app = ChatTuiApp::new(daemon, bootstrap, paths);
        (tmp, runtime, app)
    }
}
