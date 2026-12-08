//! First-run setup wizard ("launchboard") for provider, API key, model, and
//! optional computer-use MCP configuration. Runs before the normal chat UI on
//! first run, or via `miumiu setup`.

use std::path::PathBuf;

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::daemon::setup::setup_providers;
use crate::llm::catalog;
use crate::llm::codex::{self, CodexStatus};
use crate::llm::types::{ModelInfo, ProviderId};
use crate::memory::paths::RuntimePaths;
use crate::transport::setup::{
    config_needs_setup, default_model_for, detect_cua_driver, load_config_value,
};

use super::state::TuiTerminal;
use super::support::{char_byte_index, display_width, restore_terminal, setup_terminal, truncate};

pub(crate) use crate::daemon::protocol::SetupRequest as SetupChoices;

pub(crate) enum LaunchboardAction {
    Continue,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Welcome,
    Provider,
    ApiKey,
    Model,
    ComputerUse,
    Ready,
}

impl Step {
    const ALL: [Step; 6] = [
        Step::Welcome,
        Step::Provider,
        Step::ApiKey,
        Step::Model,
        Step::ComputerUse,
        Step::Ready,
    ];

    fn index(self) -> usize {
        Self::ALL.iter().position(|&s| s == self).unwrap_or(0)
    }

    fn title(self) -> &'static str {
        match self {
            Step::Welcome => "Welcome",
            Step::Provider => "Choose your provider",
            Step::ApiKey => "Authenticate",
            Step::Model => "Choose your model",
            Step::ComputerUse => "Computer use (optional)",
            Step::Ready => "You're all set",
        }
    }
}

#[derive(Default)]
struct TextField {
    value: String,
    cursor: usize,
}

impl TextField {
    fn from_value(value: String) -> Self {
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    fn set(&mut self, value: String) {
        self.cursor = value.chars().count();
        self.value = value;
    }

    fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    fn insert_char(&mut self, c: char) {
        let idx = char_byte_index(&self.value, self.cursor);
        self.value.insert(idx, c);
        self.cursor += 1;
    }

    fn insert_text(&mut self, text: &str) {
        let mut idx = char_byte_index(&self.value, self.cursor);
        for c in text.chars() {
            self.value.insert(idx, c);
            idx += c.len_utf8();
            self.cursor += 1;
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let len = self.value.chars().count() as isize;
        self.cursor = (self.cursor as isize + delta).clamp(0, len) as usize;
    }

    fn delete_at(&mut self, offset: isize) {
        let len = self.value.chars().count() as isize;
        let target = self.cursor as isize + offset;
        if target < 0 || target >= len {
            return;
        }
        let start = char_byte_index(&self.value, target as usize);
        let end = char_byte_index(&self.value, (target + 1) as usize);
        self.value.drain(start..end);
        if offset < 0 {
            self.cursor = target as usize;
        }
    }

    fn handle_edit_key(&mut self, code: KeyCode) -> bool {
        match code {
            KeyCode::Left => self.move_cursor(-1),
            KeyCode::Right => self.move_cursor(1),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.value.chars().count(),
            KeyCode::Backspace => self.delete_at(-1),
            KeyCode::Delete => self.delete_at(0),
            KeyCode::Char(c) => self.insert_char(c),
            _ => return false,
        }
        true
    }

    fn prefix_width(&self) -> u16 {
        display_width(&self.value[..char_byte_index(&self.value, self.cursor)]) as u16
    }
}

struct Launchboard {
    paths: RuntimePaths,
    config: serde_json::Value,
    step: Step,
    selected_provider: usize,
    credential_provider: ProviderId,
    base_url: TextField,
    base_url_editing: bool,
    api_key: TextField,
    show_key: bool,
    codex_status: CodexStatus,
    codex_login_requested: bool,
    codex_login_error: Option<String>,
    models: Vec<ModelInfo>,
    selected_model: usize,
    model_id: TextField,
    model_editing: bool,
    cua_path: Option<PathBuf>,
    add_cua_mcp: bool,
    should_quit: bool,
    finished: bool,
}

fn cfg_str(config: &serde_json::Value, pointer: &str) -> String {
    config.pointer(pointer).and_then(|v| v.as_str()).unwrap_or_default().to_owned()
}

fn styled_line(text: impl Into<String>, fg: Color) -> Line<'static> {
    Line::from(Span::styled(text.into(), Style::default().fg(fg)))
}

fn bold_line(text: impl Into<String>, fg: Color) -> Line<'static> {
    Line::from(Span::styled(text.into(), Style::default().fg(fg).add_modifier(Modifier::BOLD)))
}

fn selectable_line(label: &str, selected: bool, width: usize) -> Line<'static> {
    let marker = if selected { "●" } else { "○" };
    let style = if selected {
        Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    Line::from(Span::styled(truncate(&format!("  {marker} {label}"), width), style))
}

impl Launchboard {
    fn new(paths: RuntimePaths) -> Self {
        let config = load_config_value(&paths);
        let cua_path = detect_cua_driver();
        let chat_provider = config
            .pointer("/llm/routing/chat/provider")
            .and_then(|v| v.as_str())
            .and_then(ProviderId::from_route_name)
            .filter(|provider| setup_providers().contains(provider));
        let selected_provider = chat_provider
            .and_then(|p| setup_providers().iter().position(|&pp| pp == p))
            .unwrap_or(0);
        let provider_key = chat_provider.map(ProviderId::as_route_name);
        let api_key_val = provider_key
            .map(|k| cfg_str(&config, &format!("/llm/providers/{k}/apiKey")))
            .unwrap_or_default();
        let base_url_val = provider_key
            .map(|k| cfg_str(&config, &format!("/llm/providers/{k}/baseUrl")))
            .unwrap_or_default();
        let chat_model = chat_provider
            .map(|_| cfg_str(&config, "/llm/routing/chat/model"))
            .unwrap_or_default();

        Self {
            add_cua_mcp: config.pointer("/mcp/servers/cua-driver").is_some(),
            paths,
            config,
            step: Step::Welcome,
            selected_provider,
            credential_provider: chat_provider.unwrap_or(setup_providers()[0]),
            base_url: TextField::from_value(base_url_val),
            base_url_editing: false,
            api_key: TextField { value: api_key_val, cursor: 0 },
            show_key: false,
            codex_status: codex::status(),
            codex_login_requested: false,
            codex_login_error: None,
            models: Vec::new(),
            selected_model: 0,
            model_id: TextField { value: chat_model, cursor: 0 },
            model_editing: false,
            cua_path,
            should_quit: false,
            finished: false,
        }
    }

    fn chosen_provider(&self) -> ProviderId {
        setup_providers().get(self.selected_provider).copied().unwrap_or_else(|| {
            setup_providers()
                .iter()
                .copied()
                .find(|&p| p == ProviderId::OpenRouter)
                .unwrap_or(setup_providers()[0])
        })
    }

    fn select_credentials(&mut self) {
        let provider = self.chosen_provider();
        if self.credential_provider == provider {
            return;
        }
        self.credential_provider = provider;
        let base = format!("/llm/providers/{}", provider.as_route_name());
        self.api_key.set(cfg_str(&self.config, &format!("{base}/apiKey")));
        self.base_url.set(cfg_str(&self.config, &format!("{base}/baseUrl")));
        self.model_id.clear();
        self.show_key = false;
    }

    fn is_custom_base_url_selected(&self) -> bool {
        self.selected_provider >= setup_providers().len()
    }

    fn load_models(&mut self) {
        let provider = self.chosen_provider();
        self.models = catalog::load_catalog(&self.paths)
            .map(|items| {
                let mut m: Vec<_> = items.into_iter().filter(|m| m.provider == provider).collect();
                m.sort_by(|a, b| a.name.cmp(&b.name));
                m
            })
            .unwrap_or_default();
        let chat_model = (cfg_str(&self.config, "/llm/routing/chat/provider") == provider.as_route_name())
            .then(|| cfg_str(&self.config, "/llm/routing/chat/model"));
        self.selected_model = chat_model
            .and_then(|id| self.models.iter().position(|m| m.id == id))
            .unwrap_or(0);
        if self.models.is_empty() {
            self.model_editing = true;
        }
    }

    fn run(&mut self) -> Result<LaunchboardAction> {
        loop {
            let mut terminal = setup_terminal()?;
            let result = self.run_loop(&mut terminal);
            let restore = restore_terminal(&mut terminal);
            result?;
            restore?;
            if !self.codex_login_requested || self.should_quit || self.finished {
                break;
            }
            self.codex_login_requested = false;
            match codex::login() {
                Ok(status) => {
                    self.codex_status = status;
                    self.codex_login_error = None;
                    self.next_step();
                }
                Err(error) => {
                    self.codex_status = codex::status();
                    self.codex_login_error = Some(error.to_string());
                }
            }
        }
        Ok(if self.finished { LaunchboardAction::Continue } else { LaunchboardAction::Quit })
    }

    fn run_loop(&mut self, terminal: &mut TuiTerminal) -> Result<()> {
        terminal.draw(|frame| self.draw(frame))?;
        while !self.should_quit && !self.finished && !self.codex_login_requested {
            match crossterm::event::read() {
                Ok(Event::Key(key)) => self.handle_key(key),
                Ok(Event::Paste(text)) => self.handle_paste(&text),
                _ => {}
            }
            if !self.should_quit && !self.finished && !self.codex_login_requested {
                terminal.draw(|frame| self.draw(frame))?;
            }
        }
        Ok(())
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('r')
            && self.step == Step::ApiKey
            && !self.chosen_provider().uses_subscription()
        {
            self.show_key = !self.show_key;
            return;
        }
        if key.modifiers.contains(KeyModifiers::SHIFT) && key.code == KeyCode::Tab {
            self.prev_step();
            return;
        }
        if key.code == KeyCode::Tab {
            self.next_step();
            return;
        }
        match self.step {
            Step::Welcome => match key.code {
                KeyCode::Enter => self.next_step(),
                KeyCode::Esc => self.should_quit = true,
                _ => {}
            },
            Step::Provider => self.handle_provider_key(key),
            Step::ApiKey => {
                if self.chosen_provider().uses_subscription() {
                    match key.code {
                        KeyCode::Enter if self.codex_status.chatgpt_logged_in => self.next_step(),
                        KeyCode::Enter => self.codex_login_requested = true,
                        KeyCode::Esc => self.next_step(),
                        _ => {}
                    }
                } else if matches!(key.code, KeyCode::Esc | KeyCode::Enter) {
                    self.next_step();
                } else {
                    self.api_key.handle_edit_key(key.code);
                }
            }
            Step::Model => self.handle_model_key(key),
            Step::ComputerUse => match key.code {
                KeyCode::Up | KeyCode::Down => self.add_cua_mcp = !self.add_cua_mcp,
                KeyCode::Enter => {
                    if self.cua_path.is_some() {
                        self.add_cua_mcp = true;
                    }
                    self.next_step();
                }
                KeyCode::Esc => self.next_step(),
                _ => {}
            },
            Step::Ready => match key.code {
                KeyCode::Enter => {
                    if let Err(e) = persist_setup_choices(&self.paths, &self.setup_choices()) {
                        eprintln!("warning: failed to write config: {e}");
                    }
                    self.finished = true;
                }
                KeyCode::Esc => self.finished = true,
                _ => {}
            },
        }
    }

    fn handle_paste(&mut self, text: &str) {
        match self.step {
            Step::ApiKey if !self.chosen_provider().uses_subscription() => {
                self.api_key.insert_text(text);
            }
            Step::Provider if self.base_url_editing => self.base_url.insert_text(text),
            Step::Model if self.model_editing => self.model_id.insert_text(text),
            _ => {}
        }
    }

    fn handle_provider_key(&mut self, key: KeyEvent) {
        if self.base_url_editing {
            match key.code {
                KeyCode::Esc => self.base_url_editing = false,
                KeyCode::Enter
                    if self.chosen_provider() == ProviderId::Custom
                        && self.base_url.value.trim().is_empty() => {}
                KeyCode::Enter => {
                    self.base_url.set(self.base_url.value.trim().to_owned());
                    self.base_url_editing = false;
                    self.next_step();
                }
                code => {
                    self.base_url.handle_edit_key(code);
                }
            }
            return;
        }
        let total = setup_providers().len() + 1;
        match key.code {
            KeyCode::Up => self.selected_provider = self.selected_provider.saturating_sub(1),
            KeyCode::Down => self.selected_provider = (self.selected_provider + 1).min(total - 1),
            KeyCode::Enter => {
                self.select_credentials();
                if self.is_custom_base_url_selected() || self.chosen_provider() == ProviderId::Custom {
                    self.base_url_editing = true;
                } else {
                    self.next_step();
                }
            }
            KeyCode::Esc => {
                self.select_credentials();
                if self.chosen_provider() == ProviderId::Custom && self.base_url.value.trim().is_empty() {
                    self.base_url_editing = true;
                } else {
                    self.next_step();
                }
            }
            _ => {}
        }
    }

    fn handle_model_key(&mut self, key: KeyEvent) {
        if self.model_editing {
            match key.code {
                KeyCode::Esc => self.model_editing = false,
                KeyCode::Enter => {
                    self.model_editing = false;
                    self.next_step();
                }
                code => {
                    self.model_id.handle_edit_key(code);
                }
            }
            return;
        }
        let total = self.models.len() + 1;
        match key.code {
            KeyCode::Up => self.selected_model = self.selected_model.saturating_sub(1),
            KeyCode::Down => {
                self.selected_model = (self.selected_model + 1).min(total.saturating_sub(1))
            }
            KeyCode::Enter => {
                if self.selected_model >= self.models.len() {
                    self.model_editing = true;
                } else {
                    self.model_id.value = self.models[self.selected_model].id.clone();
                    self.next_step();
                }
            }
            KeyCode::Esc => self.next_step(),
            _ => {}
        }
    }

    fn next_step(&mut self) {
        let idx = self.step.index();
        if idx + 1 < Step::ALL.len() {
            self.step = Step::ALL[idx + 1];
            if self.step == Step::ApiKey && self.chosen_provider().uses_subscription() {
                self.codex_status = codex::status();
                self.codex_login_error = None;
            }
            if self.step == Step::Model {
                self.load_models();
            }
        }
    }

    fn prev_step(&mut self) {
        let idx = self.step.index();
        if idx > 0 {
            self.step = Step::ALL[idx - 1];
            self.base_url_editing = false;
            self.model_editing = false;
        }
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        frame.render_widget(Clear, area);
        let card = centered_card(area, 72, 24);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Min(1),
                Constraint::Min(8),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(card.inner(Margin::new(2, 1)));

        let current = self.step.index();
        let mut spans = Vec::new();
        for i in 0..Step::ALL.len() {
            let fg = if i <= current { Color::Cyan } else { Color::DarkGray };
            if i > 0 {
                spans.push(Span::styled("─", Style::default().fg(fg)));
            }
            spans.push(Span::styled(if i <= current { "●" } else { "○" }, Style::default().fg(fg)));
        }
        spans.push(Span::raw(format!("  Step {} of {}", current + 1, Step::ALL.len())));
        frame.render_widget(Paragraph::new(Line::from(spans)), chunks[0]);
        frame.render_widget(Paragraph::new(bold_line(self.step.title(), Color::Cyan)), chunks[1]);
        self.draw_description(frame, chunks[3]);
        match self.step {
            Step::Welcome => frame.render_widget(
                Paragraph::new(vec![
                    Line::from(""),
                    bold_line("  Press Enter to begin →", Color::Cyan),
                    Line::from(""),
                    styled_line("  Esc to quit", Color::DarkGray),
                ]),
                chunks[5],
            ),
            Step::Provider => self.draw_provider_content(frame, chunks[5]),
            Step::ApiKey => self.draw_apikey_content(frame, chunks[5]),
            Step::Model => self.draw_model_content(frame, chunks[5]),
            Step::ComputerUse => self.draw_computer_content(frame, chunks[5]),
            Step::Ready => self.draw_ready_content(frame, chunks[5]),
        }
        frame.render_widget(Paragraph::new(styled_line(self.footer_hints(), Color::DarkGray)), chunks[7]);
        frame.render_widget(Block::default().borders(Borders::ALL), card);
    }

    fn footer_hints(&self) -> &'static str {
        match self.step {
            Step::Welcome => "Enter: begin  Esc: quit  Ctrl+C: quit",
            Step::Provider if self.base_url_editing => "Enter: save  Esc: cancel  Ctrl+C: quit",
            Step::Provider => "↑/↓: select  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::ApiKey if self.chosen_provider().uses_subscription() => {
                "Enter: connect/continue  Esc: skip  Shift+Tab: back  Ctrl+C: quit"
            }
            Step::ApiKey => "Type or paste key  Enter: next  Esc: skip  Ctrl+R: reveal  Ctrl+C: quit",
            Step::Model if self.model_editing => "Enter: save  Esc: cancel  Ctrl+C: quit",
            Step::Model => "↑/↓: select  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::ComputerUse => "↑/↓: toggle  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::Ready => "Enter: start chatting  Esc: skip save  Ctrl+C: quit",
        }
    }

    fn draw_description(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let p = self.chosen_provider();
        let text = match self.step {
            Step::Welcome => format!(
                "Let's get miumiu set up. We'll configure your LLM provider, authentication, and model. You can change any of these later with `miumiu setup`.\n\nConfig file: {}",
                self.paths.config
            ),
            Step::Provider => "Choose which LLM provider to use for chat. You can also enter a custom base URL for self-hosted or proxy endpoints.".into(),
            Step::ApiKey if p.uses_subscription() => "MiuMiu reads your existing Codex ChatGPT session and sends Responses requests directly. Credentials stay out of MiuMiu config and storage. Press Enter to connect or continue when already logged in.".into(),
            Step::ApiKey => format!(
                "Paste your API key for {}. You can also set the {} environment variable instead of entering it here.",
                p.as_route_name(),
                p.api_key_env_var().unwrap_or("provider API key")
            ),
            Step::Model => "Choose a model for chat. The list is filtered by your chosen provider. You can also enter a custom model ID (e.g. for OpenRouter SKUs not in the catalog).".into(),
            Step::ComputerUse if self.cua_path.is_some() => "cua-driver was detected. Enable it to let miumiu control native desktop apps in the background (without stealing focus).".into(),
            Step::ComputerUse => "cua-driver was not found. Computer use lets miumiu control native desktop apps. Install cua-driver to enable it, or skip this step.".into(),
            Step::Ready => "Setup complete. Here's what was configured. Press Enter to start chatting.".into(),
        };
        frame.render_widget(
            Paragraph::new(text).style(Style::default().fg(Color::Gray)).wrap(Wrap { trim: false }),
            area,
        );
    }

    fn draw_provider_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines: Vec<Line> = setup_providers()
            .iter()
            .enumerate()
            .map(|(i, provider)| {
                let auth = provider.api_key_env_var().unwrap_or("ChatGPT subscription");
                let name = if *provider == ProviderId::Custom {
                    "Custom Responses API"
                } else {
                    provider.as_route_name()
                };
                selectable_line(&format!("{name}  ({auth})"), i == self.selected_provider, width)
            })
            .collect();
        let custom_label = if self.base_url.value.is_empty() {
            "Custom base URL…".into()
        } else {
            format!("Custom base URL: {}", self.base_url.value)
        };
        lines.push(selectable_line(&custom_label, self.selected_provider == setup_providers().len(), width));

        if self.base_url_editing {
            lines.push(Line::from(""));
            lines.push(styled_line("  Base URL:", Color::Gray));
            lines.push(Line::from(format!("  {}", self.base_url.value)));
            frame.set_cursor_position((area.x + 2 + self.base_url.prefix_width(), area.y + lines.len() as u16 - 1));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_apikey_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if self.chosen_provider().uses_subscription() {
            let mut lines = vec![Line::from("")];
            let (status, color) = if self.codex_status.chatgpt_logged_in {
                ("  Connected with ChatGPT", Color::Green)
            } else if self.codex_status.binary.is_none() {
                ("  Codex CLI not found", Color::Red)
            } else {
                ("  ChatGPT login required", Color::Yellow)
            };
            lines.push(bold_line(status, color));
            lines.push(styled_line(format!("  {}", self.codex_status.detail), Color::DarkGray));
            if let Some(error) = &self.codex_login_error {
                lines.push(Line::from(""));
                lines.push(styled_line(truncate(&format!("  Login failed: {error}"), area.width as usize), Color::Red));
            }
            lines.push(Line::from(""));
            lines.push(bold_line(
                if self.codex_status.chatgpt_logged_in { "  Press Enter to continue" } else { "  Press Enter to run `codex login`" },
                Color::Cyan,
            ));
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }
        let width = area.width.max(1) as usize;
        let display: String = if self.show_key {
            self.api_key.value.clone()
        } else {
            "•".repeat(self.api_key.value.chars().count())
        };
        let hint = if self.show_key { "Showing key (Ctrl+R to hide)" } else { "Key hidden (Ctrl+R to reveal)" };
        let lines = vec![
            Line::from(""),
            styled_line(truncate(&format!("  Key: {display}"), width), Color::White),
            Line::from(""),
            styled_line(format!("  {hint}"), Color::DarkGray),
        ];
        frame.render_widget(Paragraph::new(lines), area);
        frame.set_cursor_position((area.x + 7 + self.api_key.prefix_width(), area.y + 2));
    }

    fn draw_model_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines = Vec::new();
        if self.models.is_empty() && !self.model_editing {
            lines.push(styled_line("  No catalog models found for this provider.", Color::Yellow));
            lines.push(styled_line("  Enter a custom model ID below.", Color::Gray));
            lines.push(Line::from(""));
        }
        let visible = (area.height as usize).clamp(1, 8);
        let total = self.models.len() + 1;
        let start = self.selected_model.saturating_sub(visible - 1);
        let end = (start + visible).min(total);
        for i in start..end {
            let label = if let Some(m) = self.models.get(i) {
                format!("{}  {}  {}k ctx", truncate(&m.name, 30), truncate(&m.id, 36), m.limit.context / 1000)
            } else if self.model_id.value.is_empty() {
                "Custom model ID…".into()
            } else {
                format!("Custom model ID: {}", self.model_id.value)
            };
            lines.push(selectable_line(&label, i == self.selected_model, width));
        }
        if self.model_editing {
            lines.push(Line::from(""));
            lines.push(styled_line("  Model ID:", Color::Gray));
            lines.push(Line::from(format!("  {}", self.model_id.value)));
            frame.set_cursor_position((area.x + 2 + self.model_id.prefix_width(), area.y + lines.len() as u16 - 1));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_computer_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines = vec![Line::from("")];
        if let Some(path) = &self.cua_path {
            lines.push(bold_line("  ✓ cua-driver detected", Color::Green));
            lines.push(styled_line(format!("    {}", path.display()), Color::DarkGray));
            lines.push(Line::from(""));
            lines.push(selectable_line("Add cua-driver to MCP config", self.add_cua_mcp, width));
            lines.push(Line::from(""));
            lines.push(styled_line("  After setup, grant Accessibility permissions in", Color::Gray));
            lines.push(styled_line("  System Settings → Privacy & Security → Accessibility.", Color::Gray));
        } else {
            lines.push(bold_line("  ✗ cua-driver not found", Color::Red));
            lines.push(Line::from(""));
            lines.push(styled_line("  To install, visit: https://github.com/trycua/cua", Color::Gray));
            lines.push(styled_line("  Then re-run `miumiu setup` to enable it.", Color::Gray));
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_ready_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let provider = self.chosen_provider();
        let mut lines = vec![Line::from(""), styled_line(format!("  Provider: {}", provider.as_route_name()), Color::White)];
        if !self.base_url.value.is_empty() {
            lines.push(styled_line(format!("  Base URL: {}", self.base_url.value), Color::White));
        }
        if provider.uses_subscription() {
            let (s, c) = if self.codex_status.chatgpt_logged_in { ("connected", Color::Green) } else { ("not connected", Color::Yellow) };
            lines.push(styled_line(format!("  ChatGPT subscription: {s}"), c));
        } else {
            let (s, c) = if self.api_key.value.is_empty() {
                ("not set (use env var or `miumiu setup`)", Color::Yellow)
            } else {
                ("set", Color::Green)
            };
            lines.push(styled_line(format!("  API key: {s}"), c));
        }
        let model = if self.model_id.value.is_empty() { "(not set)" } else { &self.model_id.value };
        lines.push(styled_line(format!("  Model: {model}"), Color::White));
        let (cua_s, cua_c) = if self.add_cua_mcp { ("enabled", Color::Green) } else { ("skipped", Color::DarkGray) };
        lines.push(styled_line(format!("  Computer use: {cua_s}"), cua_c));
        lines.push(Line::from(""));
        lines.push(bold_line("  Press Enter to start chatting →", Color::Cyan));
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn setup_choices(&self) -> SetupChoices {
        SetupChoices {
            provider: self.chosen_provider(),
            api_key: self.api_key.value.clone(),
            base_url: self.base_url.value.clone(),
            model: if self.model_id.value.is_empty() {
                default_model_for(self.chosen_provider()).to_string()
            } else {
                self.model_id.value.clone()
            },
            add_cua_mcp: self.add_cua_mcp,
            cua_path: self.cua_path.clone(),
        }
    }
}

fn centered_card(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let width = area.width.min(max_width);
    let height = area.height.min(max_height);
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

pub(crate) fn persist_setup_choices(paths: &RuntimePaths, choices: &SetupChoices) -> Result<()> {
    let paths = paths.clone();
    let choices = choices.clone();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let daemon = crate::daemon::client::DaemonClient::connect_for_setup(&paths).await?;
                let result = daemon.apply_setup(&choices).await?;
                anyhow::ensure!(result.saved, "daemon did not save setup choices");
                anyhow::ensure!(
                    !result.restart_required,
                    "Configuration saved. Run `miumiu service stop` followed by `miumiu service start` to apply provider and model changes."
                );
                Ok(())
            })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("setup connection thread failed"))?
}

pub(crate) async fn run_if_needed(paths: &RuntimePaths) -> Result<LaunchboardAction> {
    if !config_needs_setup(paths) {
        return Ok(LaunchboardAction::Continue);
    }
    Launchboard::new(paths.clone()).run()
}

pub async fn run_setup(paths: &RuntimePaths) -> Result<()> {
    let _ = Launchboard::new(paths.clone()).run()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::setup::{needs_setup, needs_setup_with_codex_status, stub_config_json};

    fn write_stub_paths(cfg: &serde_json::Value) -> (tempfile::TempDir, RuntimePaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        std::fs::write(&paths.config, serde_json::to_string_pretty(cfg).unwrap()).unwrap();
        (tmp, paths)
    }

    fn read_cfg(paths: &RuntimePaths) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap()
    }

    #[test]
    fn provider_defaults_resolve_through_the_catalog_and_registry() {
        let mut models = catalog::parse_and_validate(catalog::BUNDLED_SEED).unwrap();
        models.extend(
            codex::parse_cached_models(
                r#"{"models":[{"slug":"gpt-5.4","visibility":"list","context_window":128000}]}"#,
            )
            .unwrap(),
        );
        for provider in ProviderId::ALL {
            let model = default_model_for(provider);
            let config: crate::llm::types::LlmConfig = serde_json::from_value(serde_json::json!({
                "providers":{"custom":{"baseUrl":"http://127.0.0.1:1/v1"}},
                "routing":{"chat":{"provider":provider.as_route_name(),"model":model}}
            }))
            .unwrap();
            let registry = crate::llm::registry::Registry::build(models.clone(), &config).unwrap();
            let route = registry
                .resolve_route(crate::llm::types::TaskType::Chat)
                .unwrap_or_else(|e| panic!("default {provider}/{model} must resolve: {e}"));
            assert_eq!((route.model.info.provider, route.model.info.id.as_str()), (provider, model));
        }
    }

    #[cfg(feature = "bundle-standard")]
    #[test]
    fn authenticated_config_with_invalid_model_enters_repair_setup() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        let mut choices = SetupChoices {
            provider: ProviderId::OpenAi,
            api_key: "isolated-test-key".into(),
            base_url: "http://127.0.0.1:1".into(),
            model: "openai/gpt-4o".into(),
            add_cua_mcp: false,
            cua_path: None,
        };
        crate::daemon::setup::persist_choices(&paths, &choices).unwrap();
        let original = std::fs::read_to_string(&paths.config).unwrap();
        assert!(!needs_setup(&load_config_value(&paths)));
        assert!(config_needs_setup(&paths));
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);

        choices.model = default_model_for(choices.provider).into();
        crate::daemon::setup::persist_valid_choices(&paths, &choices).unwrap();
        assert!(!config_needs_setup(&paths));
        assert!(!std::path::Path::new(&paths.catalog_dir).exists() && !std::path::Path::new(&paths.state_dir).exists());
    }

    #[test]
    fn provider_selection_and_navigation_use_compiled_choices() {
        let providers = setup_providers();
        let selected = providers.len() - 1;
        let provider = providers[selected];
        let (_tmp, paths) = write_stub_paths(&serde_json::json!({"llm": {
            "providers": {(provider.as_route_name()): {"apiKey":"selected-provider-key","baseUrl":"http://127.0.0.1:1"}},
            "routing":{"chat":{"provider":provider.as_route_name(),"model":"selected-model"}}
        }}));
        let board = Launchboard::new(paths);
        assert_eq!((board.selected_provider, board.chosen_provider()), (selected, provider));
        assert_eq!((board.api_key.value.as_str(), board.model_id.value.as_str()), ("selected-provider-key", "selected-model"));

        let tmp2 = tempfile::tempdir().unwrap();
        let mut nav = Launchboard::new(RuntimePaths::resolve(tmp2.path().to_str().unwrap()));
        nav.selected_provider = 0;
        for p in providers {
            assert_eq!(nav.chosen_provider(), *p);
            assert!(!nav.is_custom_base_url_selected());
            nav.handle_provider_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        assert!(nav.is_custom_base_url_selected());
        nav.handle_provider_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(nav.selected_provider, providers.len());

        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 20)).unwrap();
        term.draw(|f| nav.draw_provider_content(f, f.area())).unwrap();
        let rendered = crate::transport::tui::support::buffer_text(term.backend().buffer());
        for p in ProviderId::ALL {
            let label = if p == ProviderId::Custom { "Custom Responses API" } else { p.as_route_name() };
            assert_eq!(rendered.contains(&format!(" {label}  (")), providers.contains(&p));
        }
    }

    #[cfg(feature = "provider-custom")]
    #[test]
    fn custom_responses_collects_its_own_endpoint_and_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let mut board = Launchboard::new(RuntimePaths::resolve(tmp.path().to_str().unwrap()));
        board.step = Step::Provider;
        board.credential_provider = ProviderId::OpenRouter;
        board.api_key.set("prior-provider-key".into());
        board.base_url.set("https://old.invalid/v1".into());
        board.selected_provider = setup_providers().iter().position(|p| *p == ProviderId::Custom).unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        board.handle_provider_key(enter);
        assert!(board.base_url_editing && board.api_key.value.is_empty() && board.base_url.value.is_empty());
        board.handle_provider_key(enter);
        assert!(board.base_url_editing);
        for c in "http://127.0.0.1:4321/v1".chars() {
            board.handle_provider_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        board.handle_provider_key(enter);
        assert_eq!(board.step, Step::ApiKey);
        assert_eq!(board.chosen_provider(), ProviderId::Custom);
        assert_eq!(board.base_url.value, "http://127.0.0.1:4321/v1");
    }

    #[cfg(all(not(feature = "bundle-standard"), any(feature = "bundle-minimal", feature = "bundle-research")))]
    #[test]
    fn unsupported_config_does_not_prefill_another_providers_credentials() {
        let (_tmp, paths) = write_stub_paths(&serde_json::json!({"llm":{
            "providers":{"openai":{"apiKey":"other-provider-key","baseUrl":"http://127.0.0.1:1"}},
            "routing":{"chat":{"provider":"openai","model":"other-provider-model"}}
        }}));
        let board = Launchboard::new(paths);
        assert_eq!(board.chosen_provider(), setup_providers()[0]);
        assert!(board.api_key.value.is_empty() && board.base_url.value.is_empty() && board.model_id.value.is_empty());
        assert_eq!(board.setup_choices().model, default_model_for(setup_providers()[0]));
    }

    #[test]
    fn setup_readiness_and_stub_config() {
        let mut cfg = stub_config_json();
        assert!(needs_setup(&cfg));
        assert_eq!(cfg.pointer("/llm/routing/chat/provider").and_then(|v| v.as_str()), Some("openrouter"));
        assert_eq!(cfg.pointer("/llm/providers/openrouter/apiKey").and_then(|v| v.as_str()), Some(""));
        assert!(cfg.pointer("/mcp/servers").is_some() && cfg.pointer("/plugins/paths").is_some() && cfg.get("database").is_none());

        *cfg.pointer_mut("/llm/providers/openrouter/apiKey").unwrap() = serde_json::json!("sk-test123");
        assert!(!needs_setup(&cfg));
        assert!(needs_setup(&serde_json::json!({"llm":{"providers":{},"routing":{"chat":{"provider":"openai","model":"gpt-4o"}}}})));

        let codex_cfg = serde_json::json!({"llm":{"providers":{"codex":{}},"routing":{"chat":{"provider":"codex","model":"gpt-5.4"}}}});
        assert!(needs_setup_with_codex_status(&codex_cfg, false));
        assert!(!needs_setup_with_codex_status(&codex_cfg, true));
    }

    #[test]
    fn write_config_preserves_unrelated_keys_and_uses_default_model() {
        let mut cfg = stub_config_json();
        cfg["llm"]["providers"]["anthropic"] = serde_json::json!({ "apiKey": "sk-ant-123" });
        cfg["mcp"]["servers"]["my-server"] = serde_json::json!({ "command": "my-cmd", "args": [], "env": {} });
        cfg["customExtensionConfig"] = serde_json::json!({ "preserve": true });
        let (_tmp, paths) = write_stub_paths(&cfg);

        let mut board = Launchboard::new(paths.clone());
        let p1 = if setup_providers().contains(&ProviderId::OpenAi) { ProviderId::OpenAi } else { ProviderId::OpenRouter };
        board.selected_provider = setup_providers().iter().position(|&p| p == p1).unwrap();
        board.api_key.set("sk-openai-456".into());
        board.model_id.set("openai/gpt-4o".into());
        board.add_cua_mcp = false;
        crate::daemon::setup::persist_choices(&board.paths, &board.setup_choices()).unwrap();
        let written = read_cfg(&paths);
        assert_eq!(cfg_str(&written, &format!("/llm/providers/{}/apiKey", p1.as_route_name())), "sk-openai-456");
        assert_eq!(cfg_str(&written, "/llm/routing/chat/model"), "openai/gpt-4o");
        for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
            assert_eq!(cfg_str(&written, &format!("/llm/routing/{task}/provider")), p1.as_route_name());
        }
        assert_eq!(cfg_str(&written, "/llm/providers/anthropic/apiKey"), "sk-ant-123");
        assert_eq!(cfg_str(&written, "/mcp/servers/my-server/command"), "my-cmd");
        assert_eq!(written.pointer("/customExtensionConfig/preserve"), Some(&serde_json::Value::Bool(true)));

        // Unselected model uses provider default.
        let (_tmp2, paths2) = write_stub_paths(&stub_config_json());
        let mut b2 = Launchboard::new(paths2.clone());
        let p2 = if setup_providers().contains(&ProviderId::Anthropic) { ProviderId::Anthropic } else { ProviderId::OpenRouter };
        b2.selected_provider = setup_providers().iter().position(|&p| p == p2).unwrap();
        b2.api_key.set("sk-ant-999".into());
        b2.model_id.clear();
        crate::daemon::setup::persist_choices(&b2.paths, &b2.setup_choices()).unwrap();
        assert_eq!(cfg_str(&read_cfg(&paths2), "/llm/routing/chat/model"), default_model_for(p2));
    }

    #[test]
    #[cfg(feature = "bundle-standard")]
    fn write_config_routes_codex_without_storing_credentials() {
        let (_tmp, paths) = write_stub_paths(&stub_config_json());
        paths.bootstrap_directories().unwrap();
        let mut board = Launchboard::new(paths.clone());
        board.selected_provider = setup_providers().iter().position(|p| *p == ProviderId::Codex).unwrap();
        board.api_key.set("must-not-be-written".into());
        board.model_id.set("gpt-5.4".into());
        crate::daemon::setup::persist_choices(&board.paths, &board.setup_choices()).unwrap();
        let written = read_cfg(&paths);
        assert_eq!((cfg_str(&written, "/llm/routing/chat/provider").as_str(), cfg_str(&written, "/llm/routing/chat/model").as_str()), ("codex", "gpt-5.4"));
        assert!(written.pointer("/llm/providers/codex/apiKey").is_none());
    }

    #[test]
    fn text_field_and_card_helpers() {
        let mut f = TextField::from_value("hello".into());
        f.insert_char('!');
        assert_eq!((f.value.as_str(), f.cursor), ("hello!", 6));
        f.move_cursor(-2);
        assert_eq!(f.cursor, 4);
        f.delete_at(-1);
        assert_eq!((f.value.as_str(), f.cursor), ("helo!", 3));
        let mut f2 = TextField::default();
        f2.insert_text("abc");
        assert_eq!((f2.value.as_str(), f2.cursor), ("abc", 3));

        let area = Rect::new(0, 0, 40, 20);
        let card = centered_card(area, 72, 24);
        assert!(card.width <= area.width && card.height <= area.height && card.x >= area.x && card.y >= area.y);
    }
}
