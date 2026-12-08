use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use crossterm::event::{
    self, Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use tokio::sync::mpsc;

use crate::agent::subagent::{SubAgentEvent, SubAgentStatus};
use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonBootstrap, DaemonEventPayload};
use crate::memory::paths::RuntimePaths;
use crate::runtime::conversation::{
    ConversationEvent, ConversationItemContent, ConversationProjection, ConversationStatus,
    ConversationTurnRecord, NoticeLevel,
};
use crate::transport::input::build_file_reference_prefix;
use miumiu_contracts::progress::{TaskEvent, TaskStatus};

use super::state::{
    AppEvent, ArmedConfirmation, ChatTuiApp, DetailOverlay, FocusPane, PendingOp, TuiTerminal,
    CONFIRMATION_WINDOW, EVENT_POLL_TIMEOUT, MAX_ACTIVITY_ENTRIES, MAX_INPUT_HISTORY_ENTRIES,
    MAX_SUB_AGENTS_ENTRIES, MAX_TASKS_ENTRIES,
};
use super::support::{
    char_byte_index, extract_agent_mention, load_agents, neutralize_markdown_fence,
    restore_terminal, setup_terminal, trim_vec, truncate,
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
        let agents = load_agents(Path::new(&paths.agents_dir));
        let active_session = bootstrap.default_session_id.clone();
        let known_sessions = std::iter::once(active_session.clone())
            .chain(bootstrap.sessions.iter().map(|s| s.session_id.clone()))
            .collect();
        let mut app = Self {
            daemon,
            harness: Default::default(),
            next_harness: Default::default(),
            inspected_attempt: None,
            retry_submission: None,
            tools: Vec::new(),
            models: Vec::new(),
            chat_route: None,
            rhai_workflows: Vec::new(),
            layout: Default::default(),
            events_tx,
            events_rx,
            runtime_subscriber: None,
            conversation: Vec::new(),
            activity: Vec::new(),
            tasks: Vec::new(),
            sub_agents: Vec::new(),
            providers: Vec::new(),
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
            session_conversations: Default::default(),
            known_sessions,
            session_picker_open: false,
            session_picker_query: String::new(),
            session_picker_entries: Vec::new(),
            session_picker: Default::default(),
            redo_inputs: Vec::new(),
            active_skill: None,
            active_agent: None,
            thinking_visible: false,
            selected_block: None,
            expansion_overrides: Default::default(),
            all_operational_expanded: false,
            selection_needs_reveal: false,
            conversation_hits: Vec::new(),
            conversation_block_layouts: Vec::new(),
            detail_overlay: None,
            pending_op: None,
            next_op_id: 0,
            armed: None,
            should_quit: false,
            skills: Vec::new(),
            agents,
            slash_registry: Default::default(),
            slash_popup: Default::default(),
            file_candidates: None,
            file_popup: Default::default(),
        };
        app.apply_bootstrap(bootstrap);
        app.push_system_message(
            "Welcome to miumiu chat. Press Ctrl+P for commands or Ctrl+B for runtime details. Use `@agent` to route, `@path` to attach a file, and `!cmd` to run shell.",
        );
        app.refresh_slash_matches();
        #[cfg(not(test))]
        app.spawn_runtime_subscribers();
        app
    }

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
                if events_tx.send(fetch_resync(&daemon, &session_id).await).await.is_err() {
                    return;
                }
                while let Some(event) = events.recv().await {
                    let app_event = match event {
                        Ok(event) => match event.payload {
                            DaemonEventPayload::Conversation(e) => AppEvent::Conversation(e),
                            DaemonEventPayload::Task(e) => AppEvent::Task(e),
                            DaemonEventPayload::SubAgent(e) => AppEvent::SubAgent(e),
                            DaemonEventPayload::HarnessChanged(view) => {
                                AppEvent::Harness(session_id.clone(), view)
                            }
                            DaemonEventPayload::ProjectsChanged(_)
                            | DaemonEventPayload::SessionsChanged(_) => continue,
                            DaemonEventPayload::ResyncRequired => {
                                fetch_resync(&daemon, &session_id).await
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
                        self.expire_confirmations(Instant::now());
                        terminal.draw(|frame| self.draw(frame))?;
                        continue;
                    }
                }
            } else {
                self.events_rx.recv().await
            };
            let Some(event) = event else { break };
            self.handle_app_event(event).await;
            if !self.should_quit {
                terminal.draw(|frame| self.draw(frame))?;
            }
        }

        drop(crossterm_thread);
        Ok(())
    }

    pub(crate) async fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Harness(session, view) if session == self.active_session => {
                self.harness = view;
            }
            AppEvent::Harness(_, _) => {}
            AppEvent::Conversation(event) => self.handle_conversation_event(event),
            AppEvent::Task(task_event) => self.apply_task_event(task_event),
            AppEvent::SubAgent(subagent_event) => self.apply_subagent_event(subagent_event),
            AppEvent::RuntimeResync {
                session,
                tasks,
                sub_agents,
            } if session.session_id == self.active_session => {
                self.harness.draft = None;
                self.conversation = session.conversations;
                self.tools = session.tools;
                self.tasks = tasks;
                self.sub_agents = sub_agents;
            }
            AppEvent::RuntimeResync { .. } => {}
            AppEvent::DaemonUnavailable(error) => {
                self.harness.draft = None;
                self.push_system_message(&format!("Daemon event stream unavailable: {error}"));
            }
            AppEvent::DaemonResult {
                operation_id,
                result,
            } if self.pending_op == Some(PendingOp::Daemon(operation_id)) => {
                self.pending_op = None;
                match result {
                    Ok(message) if !message.is_empty() => self.push_system_message(&message),
                    Ok(_) => {}
                    Err(error) => {
                        self.push_system_message(&format!("Daemon command failed: {error}"))
                    }
                }
            }
            AppEvent::TurnFinished {
                client_turn_id,
                result,
            } if self.pending_op == Some(PendingOp::Turn(client_turn_id)) => {
                self.pending_op = None;
                if let Err(error) = result {
                    self.push_system_message(&format!("Turn failed: {error}"));
                }
            }
            AppEvent::DaemonResult { .. } | AppEvent::TurnFinished { .. } => {}
            AppEvent::Crossterm(ev) => match ev {
                CrosstermEvent::Key(key) => self.handle_key_event(key).await,
                CrosstermEvent::Mouse(mouse) => {
                    self.armed = None;
                    self.handle_mouse_event(mouse).await;
                }
                CrosstermEvent::Resize(_, _) => {}
                CrosstermEvent::FocusGained | CrosstermEvent::FocusLost => {
                    self.armed = None;
                }
                CrosstermEvent::Paste(text) => {
                    self.armed = None;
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
    }

    async fn handle_key_event(&mut self, key: KeyEvent) {
        if matches!(key.kind, KeyEventKind::Release | KeyEventKind::Repeat) {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            if self.detail_overlay.is_some() {
                self.detail_overlay = None;
            } else if self.session_picker_open {
                self.close_session_picker();
            } else if self.focus == FocusPane::Input
                && (self.slash_popup_visible() || self.file_popup_visible())
            {
                self.slash_popup.clear();
                self.file_popup.clear();
            } else if self.is_pending() {
                self.handle_abort_command().await;
                if matches!(self.armed, Some((ArmedConfirmation::Quit, _))) {
                    self.armed = None;
                }
            } else if !self.input.is_empty() {
                self.armed = Some((
                    ArmedConfirmation::Clear,
                    Instant::now() + CONFIRMATION_WINDOW,
                ));
            } else {
                self.armed = Some((
                    ArmedConfirmation::Quit,
                    Instant::now() + CONFIRMATION_WINDOW,
                ));
            }
            return;
        }

        let now = Instant::now();
        if key.kind == KeyEventKind::Press
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
        {
            if self.armed_as(ArmedConfirmation::Quit, now) {
                self.armed = None;
                self.should_quit = true;
                return;
            }
            if self.armed_as(ArmedConfirmation::Clear, now) {
                self.clear_input_draft();
                self.armed = None;
                return;
            }
        }

        if !matches!(self.armed, Some((ArmedConfirmation::Clear, _)) if key.code == KeyCode::Esc) {
            self.armed = None;
        }

        if self.detail_overlay.is_some() {
            self.handle_detail_key(key);
            return;
        }
        if self.session_picker_open {
            if ctrl && key.code == KeyCode::Char('p') {
                self.close_session_picker();
            } else {
                self.handle_session_picker_key(key).await;
                return;
            }
        }

        if ctrl {
            match key.code {
                KeyCode::Char('p') => {
                    self.focus = FocusPane::Input;
                    if !self.input.trim_start().starts_with('/') {
                        self.input = "/".to_string();
                        self.cursor = 1;
                    }
                    self.refresh_slash_matches();
                    self.file_popup.clear();
                    return;
                }
                KeyCode::Char('b') => {
                    self.toggle_panel();
                    return;
                }
                KeyCode::Char('o') => {
                    self.all_operational_expanded = !self.all_operational_expanded;
                    self.expansion_overrides.clear();
                    self.selection_needs_reveal = true;
                    return;
                }
                KeyCode::Char('t') => {
                    self.thinking_visible = !self.thinking_visible;
                    self.selection_needs_reveal = true;
                    return;
                }
                _ => {}
            }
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
                    self.slash_popup.clear();
                    self.file_popup.clear();
                    self.armed = None;
                } else if self.is_pending() {
                    self.handle_abort_command().await;
                    self.armed = None;
                } else if self.focus != FocusPane::Input {
                    self.focus = FocusPane::Input;
                    self.armed = None;
                } else if self.input.is_empty() {
                    self.armed = None;
                } else {
                    self.armed = Some((
                        ArmedConfirmation::Clear,
                        Instant::now() + CONFIRMATION_WINDOW,
                    ));
                }
            }
            KeyCode::Up | KeyCode::Down => {
                let dir: i8 = if key.code == KeyCode::Up { -1 } else { 1 };
                if self.focus == FocusPane::Input && self.slash_popup_visible() {
                    if dir < 0 {
                        self.slash_popup.select_prev();
                    } else {
                        self.slash_popup.select_next();
                    }
                } else if self.focus == FocusPane::Input && self.file_popup_visible() {
                    if dir < 0 {
                        self.file_popup.select_prev();
                    } else {
                        self.file_popup.select_next();
                    }
                } else if self.focus == FocusPane::Input {
                    if !self.move_cursor_vertical(dir) {
                        if dir < 0 {
                            self.history_previous();
                        } else {
                            self.history_next();
                        }
                    }
                    self.refresh_file_matches().await;
                } else if self.focus == FocusPane::Conversation {
                    self.select_conversation_block(dir);
                } else {
                    self.scroll_focused(dir as isize);
                }
            }
            KeyCode::PageUp => self.scroll_focused(-8),
            KeyCode::PageDown => self.scroll_focused(8),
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
            _ if self.focus == FocusPane::Input => self.handle_input_key(key).await,
            _ => {}
        }
    }

    pub(crate) fn clear_input_draft(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.reset_history_navigation();
        self.refresh_slash_matches();
        self.file_popup.clear();
    }

    async fn handle_session_picker_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.close_session_picker(),
            KeyCode::Up => self.session_picker.select_prev(),
            KeyCode::Down => self.session_picker.select_next(),
            KeyCode::PageUp => {
                for _ in 0..5 {
                    self.session_picker.select_prev();
                }
            }
            KeyCode::PageDown => {
                for _ in 0..5 {
                    self.session_picker.select_next();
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
    }

    async fn handle_input_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT) {
            self.detach_history_navigation();
            self.insert_text("\n");
            self.refresh_file_matches().await;
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('a') => self.cursor = self.current_line_start(),
                KeyCode::Char('e') => self.cursor = self.current_line_end(),
                KeyCode::Char('w') => {
                    self.detach_history_navigation();
                    self.delete_char_range(self.previous_word_start(), self.cursor);
                }
                KeyCode::Char('u') => {
                    self.detach_history_navigation();
                    self.delete_char_range(self.current_line_start(), self.cursor);
                }
                KeyCode::Char('k') => {
                    self.detach_history_navigation();
                    self.delete_char_range(self.cursor, self.current_line_end());
                }
                KeyCode::Char('d') => {
                    self.detach_history_navigation();
                    let end = (self.cursor + 1).min(self.input.chars().count());
                    self.delete_char_range(self.cursor, end);
                }
                _ => return,
            }
            self.refresh_slash_matches();
            self.refresh_file_matches().await;
            return;
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            match key.code {
                KeyCode::Char('b') | KeyCode::Left => self.cursor = self.previous_word_start(),
                KeyCode::Char('f') | KeyCode::Right => self.cursor = self.next_word_end(),
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Enter => {
                if self.model_popup_visible() {
                    if self.apply_selected_slash_completion() {
                        self.submit_input().await;
                    }
                } else if self.should_complete_slash_on_enter() {
                    let _ = self.apply_selected_slash_completion();
                } else if self.file_popup_visible() && self.should_complete_file_on_enter() {
                    let _ = self.apply_selected_file_completion();
                } else {
                    self.submit_input().await;
                }
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.detach_history_navigation();
                self.delete_char_range(self.cursor - 1, self.cursor);
                self.refresh_slash_matches();
            }
            KeyCode::Delete if self.cursor < self.input.chars().count() => {
                self.detach_history_navigation();
                self.delete_char_range(self.cursor, self.cursor + 1);
                self.refresh_slash_matches();
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.chars().count()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.chars().count(),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.detach_history_navigation();
                let byte_pos = char_byte_index(&self.input, self.cursor);
                self.input.insert(byte_pos, c);
                self.cursor += 1;
                self.refresh_slash_matches();
            }
            _ => {}
        }

        self.refresh_file_matches().await;
    }

    fn current_line_start(&self) -> usize {
        self.input
            .chars()
            .take(self.cursor)
            .collect::<Vec<_>>()
            .iter()
            .rposition(|ch| *ch == '\n')
            .map_or(0, |index| index + 1)
    }

    fn current_line_end(&self) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        chars[self.cursor.min(chars.len())..]
            .iter()
            .position(|ch| *ch == '\n')
            .map_or(chars.len(), |offset| self.cursor + offset)
    }

    fn previous_word_start(&self) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut cursor = self.cursor.min(chars.len());
        while cursor > 0 && chars[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        while cursor > 0 && !chars[cursor - 1].is_whitespace() {
            cursor -= 1;
        }
        cursor
    }

    fn next_word_end(&self) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let mut cursor = self.cursor.min(chars.len());
        while cursor < chars.len() && !chars[cursor].is_whitespace() {
            cursor += 1;
        }
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        cursor
    }

    fn delete_char_range(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let byte_start = char_byte_index(&self.input, start);
        let byte_end = char_byte_index(&self.input, end);
        self.input.drain(byte_start..byte_end);
        self.cursor = start;
    }

    fn move_cursor_vertical(&mut self, direction: i8) -> bool {
        let chars: Vec<char> = self.input.chars().collect();
        let cursor = self.cursor.min(chars.len());
        let line_start = chars[..cursor]
            .iter()
            .rposition(|ch| *ch == '\n')
            .map_or(0, |index| index + 1);
        let column = cursor - line_start;

        match direction {
            -1 if line_start > 0 => {
                let prev_end = line_start - 1;
                let prev_start = chars[..prev_end]
                    .iter()
                    .rposition(|ch| *ch == '\n')
                    .map_or(0, |index| index + 1);
                self.cursor = prev_start + column.min(prev_end.saturating_sub(prev_start));
                true
            }
            1 => {
                let Some(line_end_offset) = chars[cursor..].iter().position(|ch| *ch == '\n') else {
                    return false;
                };
                let next_start = cursor + line_end_offset + 1;
                let next_end = chars[next_start..]
                    .iter()
                    .position(|ch| *ch == '\n')
                    .map_or(chars.len(), |offset| next_start + offset);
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
            self.reset_history_navigation();
        }
    }

    fn reset_history_navigation(&mut self) {
        self.history_index = None;
        self.history_draft.clear();
    }

    fn rect_has(rect: Rect, pos: (u16, u16)) -> bool {
        rect.contains(ratatui::layout::Position::new(pos.0, pos.1))
    }

    async fn handle_mouse_event(&mut self, mouse: MouseEvent) {
        let position = (mouse.column, mouse.row);
        if let Some(detail) = self.detail_overlay.as_mut() {
            match mouse.kind {
                MouseEventKind::ScrollUp => detail.scroll = detail.scroll.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    detail.scroll = (detail.scroll + 1).min(detail.max_scroll);
                }
                _ => {}
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left)
                if (self.session_picker_open
                    || self.slash_popup_visible()
                    || self.file_popup_visible())
                    && Self::rect_has(self.layout.active_popup, position) =>
            {
                if popup_content_contains(self.layout.active_popup, position) {
                    let local_row = position.1.saturating_sub(self.layout.active_popup.y + 1);
                    if self.session_picker_open {
                        let index = self.session_picker.scroll + usize::from(local_row / 2);
                        if index < self.session_picker.len() {
                            self.session_picker.selected = index;
                            self.activate_selected_session().await;
                        }
                    } else if self.slash_popup_visible() {
                        self.focus = FocusPane::Input;
                        let _ = self
                            .complete_slash_at_index(self.slash_popup.scroll + usize::from(local_row));
                    } else {
                        self.focus = FocusPane::Input;
                        let _ = self
                            .complete_file_at_index(self.file_popup.scroll + usize::from(local_row));
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if Self::rect_has(self.layout.input, position) {
                    self.focus = FocusPane::Input;
                } else if Self::rect_has(self.layout.conversation, position) {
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
                } else if Self::rect_has(self.layout.right_panel, position) {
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
    }

    fn scroll_open_popup(&mut self, position: (u16, u16), up: bool) -> bool {
        let popup_kind = if self.session_picker_open {
            0
        } else if self.slash_popup_visible() {
            1
        } else if self.file_popup_visible() {
            2
        } else {
            return false;
        };
        if Self::rect_has(self.layout.active_popup, position) {
            match (popup_kind, up) {
                (0, true) => self.session_picker.select_prev(),
                (0, false) => self.session_picker.select_next(),
                (1, true) => self.slash_popup.select_prev(),
                (1, false) => self.slash_popup.select_next(),
                (2, true) => self.file_popup.select_prev(),
                (2, false) => self.file_popup.select_next(),
                _ => {}
            }
        }
        true
    }

    fn scroll_by_pointer(&mut self, position: (u16, u16), up: bool) {
        if Self::rect_has(self.layout.conversation, position) {
            self.focus = FocusPane::Conversation;
        } else if Self::rect_has(self.layout.right_panel, position) {
            self.focus = FocusPane::RightPanel;
        } else {
            return;
        }
        self.scroll_focused(if up { -1 } else { 1 });
    }

    fn scroll_focused(&mut self, delta: isize) {
        match self.focus {
            FocusPane::Conversation if delta < 0 => {
                self.follow_latest = false;
                self.conversation_scroll = self
                    .conversation_scroll
                    .saturating_sub(delta.unsigned_abs());
            }
            FocusPane::Conversation => self.scroll_conversation_down(delta as usize),
            FocusPane::RightPanel if delta < 0 => {
                self.right_panel_scroll = self
                    .right_panel_scroll
                    .saturating_sub(delta.unsigned_abs());
            }
            FocusPane::RightPanel => {
                self.right_panel_scroll = self.right_panel_scroll.saturating_add(delta as usize);
            }
            FocusPane::Input => {}
        }
    }

    fn scroll_conversation_down(&mut self, lines: usize) {
        self.conversation_scroll += lines;
        if self.conversation_scroll >= self.conversation_max_scroll {
            self.conversation_scroll = self.conversation_max_scroll;
            self.follow_latest = true;
        }
    }

    pub(crate) fn toggle_panel(&mut self) {
        self.panel_visible = !self.panel_visible;
        if !self.panel_visible && self.focus == FocusPane::RightPanel {
            self.focus = FocusPane::Input;
        }
    }

    fn insert_text(&mut self, text: &str) {
        self.detach_history_navigation();
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let byte_pos = char_byte_index(&self.input, self.cursor);
        self.input.insert_str(byte_pos, &text);
        self.cursor += text.chars().count();
        self.refresh_slash_matches();
    }

    pub(crate) async fn submit_input(&mut self) {
        if self.is_pending() && !self.input.trim_start().starts_with("/harness ") {
            self.push_system_message(
                "Use /harness followup, steer or inject to queue input during this turn.",
            );
            return;
        }

        let input = self.input.trim().to_string();
        if input.is_empty() {
            return;
        }

        self.record_input_history(&input);
        self.input.clear();
        self.cursor = 0;
        self.reset_history_navigation();
        self.refresh_slash_matches();
        self.file_popup.clear();

        if input.starts_with('/') {
            self.handle_command(&input).await;
        } else if input.starts_with('!') {
            self.start_shell_command(input);
        } else {
            self.start_turn(input).await;
        }
    }

    pub(crate) async fn start_turn(&mut self, original_input: String) {
        self.start_turn_inner(original_input, true).await;
    }

    pub(crate) async fn replay_turn(&mut self, original_input: String) {
        self.start_turn_inner(original_input, false).await;
    }

    pub(crate) async fn start_turn_inner(&mut self, original_input: String, clear_redo: bool) {
        let (turn_agent, cleaned_input) = extract_agent_mention(&original_input, &self.agents);
        let cleaned_input = cleaned_input.trim().to_string();
        if cleaned_input.is_empty() {
            self.push_system_message("Message is empty after removing @agent mention.");
            return;
        }

        let routed_agent = turn_agent.or_else(|| self.active_agent.clone());
        if clear_redo {
            self.redo_inputs.clear();
        }
        let client_turn_id = self.next_op_id();
        self.pending_op = Some(PendingOp::Turn(client_turn_id));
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
        let mut submission =
            crate::daemon::client::ChatSubmission::new(original_input, model_input);
        submission.harness = std::mem::take(&mut self.next_harness);
        self.retry_submission = Some(submission.clone());
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = async {
                let mut events = match daemon.submit_chat(&session_id, &submission).await? {
                    crate::daemon::client::ChatResponse::Stream { events, .. } => events,
                    crate::daemon::client::ChatResponse::Existing(_) => return anyhow::Ok(()),
                };
                while let Some(event) = events.recv().await {
                    match event.map_err(anyhow::Error::msg)? {
                        crate::agent::types::AgentEvent::Done { .. } => break,
                        crate::agent::types::AgentEvent::Error { message } => {
                            anyhow::bail!(message)
                        }
                        _ => {}
                    }
                }
                anyhow::Ok(())
            }
            .await
            .map_err(|e| e.to_string());
            let _ = events_tx
                .send(AppEvent::TurnFinished {
                    client_turn_id,
                    result,
                })
                .await;
        });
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
                    self.push_activity(format!("tool end: {tool_name} -> {}", truncate(summary, 60)));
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
                self.tasks.retain(|entry| entry.id != info.id);
                self.tasks.insert(0, info);
                evict_oldest_matching(&mut self.tasks, MAX_TASKS_ENTRIES, |e| {
                    !matches!(e.status, TaskStatus::Running)
                });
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
                evict_oldest_matching(&mut self.tasks, MAX_TASKS_ENTRIES, |e| {
                    !matches!(e.status, TaskStatus::Running)
                });
            }
        }
    }

    fn apply_subagent_event(&mut self, event: SubAgentEvent) {
        match event {
            SubAgentEvent::Registered(info) => {
                self.sub_agents.retain(|entry| entry.id != info.id);
                self.sub_agents.insert(0, info);
                evict_oldest_matching(&mut self.sub_agents, MAX_SUB_AGENTS_ENTRIES, |e| {
                    matches!(
                        e.status,
                        SubAgentStatus::Done | SubAgentStatus::Failed | SubAgentStatus::Aborted
                    )
                });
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
                    entry.last_text = Some(truncate_tail(&merged, 240));
                }
            }
            SubAgentEvent::Finished { id, status, error } => {
                if let Some(entry) = self.sub_agents.iter_mut().find(|entry| entry.id == id) {
                    entry.status = status;
                    entry.error = error;
                    entry.finished_at_ts = Some(chrono::Utc::now().timestamp_millis());
                }
                evict_oldest_matching(&mut self.sub_agents, MAX_SUB_AGENTS_ENTRIES, |e| {
                    matches!(
                        e.status,
                        SubAgentStatus::Done | SubAgentStatus::Failed | SubAgentStatus::Aborted
                    )
                });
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
                "## Command\n\n`{command}`\n\nExit code: `{}`\n\n```text\n{}\n```",
                exit_code.map_or_else(|| "unknown".to_string(), |c| c.to_string()),
                neutralize_markdown_fence(&output),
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
                            let detail = match self
                                .daemon
                                .get_json::<crate::runtime::store::ToolCallEntry>(
                                    &format!(
                                        "/v1/tools/calls/{}",
                                        crate::daemon::protocol::path_segment(&tool_call_id)
                                            .unwrap_or_else(|_| tool_call_id.clone())
                                    ),
                                    &[],
                                )
                                .await
                            {
                                Ok(call) => format!(
                                    "## Tool: {tool_name}\n\n{summary}\n\n### Arguments\n\n```json\n{}\n```\n\n### Result\n\n```json\n{}\n```{}",
                                    neutralize_markdown_fence(&pretty_json_or_text(
                                        call.arguments_json.as_deref().unwrap_or("null")
                                    )),
                                    neutralize_markdown_fence(&pretty_json_or_text(
                                        call.result_json.as_deref().unwrap_or("null")
                                    )),
                                    call.error
                                        .map(|e| format!("\n\nError: {e}"))
                                        .unwrap_or_default(),
                                ),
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

async fn fetch_resync(daemon: &DaemonClient, session_id: &str) -> AppEvent {
    match tokio::join!(daemon.session(session_id), daemon.bootstrap()) {
        (Ok(session), Ok(bootstrap)) => AppEvent::RuntimeResync {
            session,
            tasks: bootstrap.tasks,
            sub_agents: bootstrap.sub_agents,
        },
        (Err(error), _) | (_, Err(error)) => AppEvent::DaemonUnavailable(error.to_string()),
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
    if let Some(existing) = turns.iter_mut().find(|existing| existing.run_id == turn.run_id) {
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

fn evict_oldest_matching<T>(entries: &mut Vec<T>, max: usize, mut can_evict: impl FnMut(&T) -> bool) {
    while entries.len() > max {
        match entries.iter().rposition(&mut can_evict) {
            Some(idx) => {
                entries.remove(idx);
            }
            None => break,
        }
    }
}

fn truncate_tail(s: &str, max: usize) -> String {
    let count = s.chars().count();
    if count <= max {
        s.to_string()
    } else {
        s.chars().skip(count - max).collect()
    }
}

fn popup_content_contains(rect: Rect, position: (u16, u16)) -> bool {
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
    use crossterm::event::{
        Event as CrosstermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
        MouseEvent, MouseEventKind,
    };

    use super::{
        apply_conversation_event, popup_content_contains, replace_turn, ArmedConfirmation,
        ChatTuiApp, DetailOverlay, PendingOp, CONFIRMATION_WINDOW,
    };
    use crate::runtime::conversation::{
        ConversationEvent, ConversationItemContent, ConversationItemRecord, ConversationStatus,
        ConversationTurnRecord,
    };
    use crate::runtime::run::RunKind;
    use crate::transport::tui::state::stub_app;

    async fn press(app: &mut ChatTuiApp, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_key_event(KeyEvent::new(code, modifiers)).await;
    }

    async fn key_kind(
        app: &mut ChatTuiApp,
        code: KeyCode,
        modifiers: KeyModifiers,
        kind: KeyEventKind,
    ) {
        app.handle_key_event(KeyEvent::new_with_kind(code, modifiers, kind))
            .await;
    }

    #[test]
    fn broadcast_resync_replaces_partial_turn_with_durable_snapshot() {
        let mut turns = vec![ConversationTurnRecord::new(
            "session",
            "run",
            RunKind::Chat,
            "hello",
        )];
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
            ConversationItemContent::AssistantMessage { text } if text == "complete durable answer"
        ));
    }

    #[tokio::test]
    async fn ctrl_c_never_aborts_and_quits_in_one_gesture() {
        let mut app = stub_app();
        app.pending_op = Some(PendingOp::Daemon(0));
        app.input = "keep this draft".to_string();
        app.cursor = app.input.chars().count();

        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert!(!app.should_quit);
        assert_eq!(app.input, "keep this draft");
        assert!(app.armed.is_none());

        app.pending_op = None;
        app.input.clear();
        app.cursor = 0;
        key_kind(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL, KeyEventKind::Release).await;
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert!(!app.should_quit);
        assert!(matches!(app.armed, Some((ArmedConfirmation::Quit, _))));

        key_kind(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL, KeyEventKind::Repeat).await;
        assert!(!app.should_quit);

        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert!(!app.should_quit);
        press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT).await;
        assert!(!app.should_quit);
        assert!(app.armed.is_none());
        assert_eq!(app.input, "\n");

        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert_eq!(app.input, "\n");
        assert!(matches!(app.armed, Some((ArmedConfirmation::Clear, _))));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.input.is_empty());

        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert!(matches!(app.armed, Some((ArmedConfirmation::Quit, _))));
        key_kind(&mut app, KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat).await;
        assert!(!app.should_quit);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.should_quit);
    }

    #[tokio::test]
    async fn escape_and_ctrl_c_dismiss_inner_surfaces_before_work() {
        let mut app = stub_app();
        app.pending_op = Some(PendingOp::Daemon(0));
        app.session_picker_open = true;

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(!app.session_picker_open);
        assert!(app.is_pending());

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
        .await;
        assert_eq!(app.detail_overlay.as_ref().map(|d| d.scroll), Some(2));
        assert_eq!(app.conversation_scroll, 4);

        app.handle_mouse_event(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        })
        .await;
        assert_eq!(app.focus, super::FocusPane::Input);
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert!(app.detail_overlay.is_none());
        assert!(app.is_pending());
        assert!(!app.should_quit);

        app.pending_op = None;
        app.input = "/".to_string();
        app.cursor = 1;
        app.refresh_slash_matches();
        app.layout.active_popup = ratatui::layout::Rect::new(0, 0, 24, 6);
        app.conversation_scroll = 4;
        let selected = app.slash_popup.selected;
        assert!(app.scroll_open_popup((1, 1), false));
        assert_ne!(app.slash_popup.selected, selected);
        assert_eq!(app.conversation_scroll, 4);
        let selected = app.slash_popup.selected;
        assert!(app.scroll_open_popup((40, 8), false));
        assert_eq!(app.slash_popup.selected, selected);
        assert_eq!(app.conversation_scroll, 4);

        app.input = "/he".to_string();
        app.cursor = 3;
        app.refresh_slash_matches();
        assert!(app.slash_popup_visible());

        key_kind(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL, KeyEventKind::Release).await;
        press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert_eq!(app.input, "/he");
        assert!(!app.slash_popup_visible());
        assert!(app.armed.is_none());

        app.refresh_slash_matches();
        assert!(app.slash_popup_visible());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_eq!(app.input, "/he");
        assert!(!app.slash_popup_visible());
        assert!(app.armed.is_none());

        key_kind(&mut app, KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release).await;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_eq!(app.input, "/he");
        let (_, deadline) = app.armed.expect("clear should be armed");

        key_kind(&mut app, KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Repeat).await;
        assert_eq!(app.input, "/he");

        app.expire_confirmations(deadline);
        assert!(app.armed.is_none());

        key_kind(&mut app, KeyCode::Esc, KeyModifiers::NONE, KeyEventKind::Release).await;
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT).await;
        assert_eq!(app.input, "/he\n");

        app.input = "/he".to_string();
        app.cursor = 3;
        app.armed = Some((
            ArmedConfirmation::Clear,
            std::time::Instant::now() + CONFIRMATION_WINDOW,
        ));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE).await;
        assert!(app.input.is_empty());
        assert_eq!(app.cursor, 0);
    }

    #[tokio::test]
    async fn legacy_press_repeat_cannot_erase_a_preserved_draft() {
        let mut app = stub_app();
        app.pending_op = Some(PendingOp::Daemon(0));
        app.input = "/he".to_string();
        app.cursor = 3;
        app.refresh_slash_matches();

        for _ in 0..6 {
            press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        }
        assert!(app.is_pending());
        assert_eq!(app.input, "/he");
        assert!(app.armed.is_none());
        assert!(!app.should_quit);
    }

    #[tokio::test]
    async fn stale_turn_and_daemon_completions_cannot_clear_current_pending_op() {
        let mut app = stub_app();
        app.pending_op = Some(PendingOp::Turn(2));
        app.handle_app_event(super::AppEvent::TurnFinished {
            client_turn_id: 1,
            result: Ok(()),
        })
        .await;
        assert_eq!(app.pending_op, Some(PendingOp::Turn(2)));
        app.handle_app_event(super::AppEvent::TurnFinished {
            client_turn_id: 2,
            result: Ok(()),
        })
        .await;
        assert_eq!(app.pending_op, None);

        app.pending_op = Some(PendingOp::Daemon(2));
        app.handle_app_event(super::AppEvent::DaemonResult {
            operation_id: 1,
            result: Ok("old".to_string()),
        })
        .await;
        assert_eq!(app.pending_op, Some(PendingOp::Daemon(2)));
        app.handle_app_event(super::AppEvent::DaemonResult {
            operation_id: 2,
            result: Ok("current".to_string()),
        })
        .await;
        assert_eq!(app.pending_op, None);
    }

    #[tokio::test]
    async fn paste_cancels_stale_confirmation() {
        let mut app = stub_app();
        app.input = "draft".to_string();
        app.cursor = 5;
        app.armed = Some((
            ArmedConfirmation::Clear,
            std::time::Instant::now() + CONFIRMATION_WINDOW,
        ));
        app.handle_app_event(super::AppEvent::Crossterm(CrosstermEvent::Paste(
            " pasted".to_string(),
        )))
        .await;
        assert_eq!(app.input, "draft pasted");
        assert!(app.armed.is_none());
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
}
