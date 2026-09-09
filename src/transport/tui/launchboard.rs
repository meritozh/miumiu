//! First-run setup wizard ("launchboard") that guides users through
//! configuring their LLM provider, API key, model, and optionally computer use
//! (cua-driver MCP). Runs before the normal chat UI on first run, or on demand
//! via `miumiu setup`.
//!
//! This is a self-contained TUI mini-app: it does not depend on `ChatRuntime`,
//! the registry, or the agent turn machinery. It only reads/writes the config
//! file and the model catalog.

use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Terminal;

use crate::llm::catalog;
use crate::llm::codex::{self, CodexStatus};
use crate::llm::types::{ModelInfo, ProviderId};
use crate::memory::paths::RuntimePaths;

use super::support::{display_width, restore_terminal, setup_terminal, truncate, wrap_text};

/// Outcome of the launchboard, returned to the caller in `tui.rs`.
pub(crate) enum LaunchboardAction {
    /// User finished (or skipped) the wizard — proceed to the chat UI.
    Continue,
    /// User aborted — exit the process without starting chat.
    Quit,
}

/// The six wizard steps, in order.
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

/// The launchboard state machine. Holds all per-step input, the loaded config,
/// and the detected cua-driver status.
struct Launchboard {
    paths: RuntimePaths,
    step: Step,
    config: serde_json::Value,

    // Step 2: Provider
    selected_provider: usize,
    custom_base_url: String,
    base_url_cursor: usize,
    base_url_editing: bool,

    // Step 3: API Key
    api_key: String,
    api_key_cursor: usize,
    show_key: bool,
    codex_status: CodexStatus,
    codex_login_requested: bool,
    codex_login_error: Option<String>,

    // Step 4: Model
    models: Vec<ModelInfo>,
    selected_model: usize,
    custom_model_id: String,
    model_cursor: usize,
    model_editing: bool,

    // Step 5: Computer use
    cua_detected: bool,
    cua_path: Option<PathBuf>,
    add_cua_mcp: bool,

    should_quit: bool,
    finished: bool,
}

impl Launchboard {
    fn new(paths: RuntimePaths) -> Self {
        let config = load_config_value(&paths);
        let cua_path = detect_cua_driver();
        let cua_detected = cua_path.is_some();

        // Pre-select the provider currently in the chat route, if any.
        let chat_provider = config
            .pointer("/llm/routing/chat/provider")
            .and_then(|v| v.as_str())
            .and_then(ProviderId::from_route_name);
        let selected_provider = chat_provider
            .and_then(|p| ProviderId::ALL.iter().position(|&pp| pp == p))
            .unwrap_or(0);

        // Pre-load the API key from the chat provider's config, if any.
        let api_key = chat_provider
            .and_then(|p| {
                config
                    .pointer(&format!("/llm/providers/{}/apiKey", p.as_route_name()))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();

        // Pre-load the custom base URL, if any.
        let custom_base_url = chat_provider
            .and_then(|p| {
                config
                    .pointer(&format!("/llm/providers/{}/baseUrl", p.as_route_name()))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default();
        let base_url_cursor = custom_base_url.chars().count();

        // Pre-load the chat model, if any.
        let chat_model = config
            .pointer("/llm/routing/chat/model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_default();

        // Check if cua-driver MCP is already configured.
        let add_cua_mcp = config.pointer("/mcp/servers/cua-driver").is_some();
        let codex_status = codex::status();

        Self {
            paths,
            step: Step::Welcome,
            config,
            selected_provider,
            custom_base_url,
            base_url_cursor,
            base_url_editing: false,
            api_key,
            api_key_cursor: 0,
            show_key: false,
            codex_status,
            codex_login_requested: false,
            codex_login_error: None,
            models: Vec::new(),
            selected_model: 0,
            custom_model_id: chat_model,
            model_cursor: 0,
            model_editing: false,
            cua_detected,
            cua_path,
            add_cua_mcp,
            should_quit: false,
            finished: false,
        }
    }

    /// The provider chosen in step 2 (or the first one if somehow out of range).
    fn chosen_provider(&self) -> ProviderId {
        ProviderId::ALL
            .get(self.selected_provider)
            .copied()
            .unwrap_or(ProviderId::OpenRouter)
    }

    /// Whether the "Custom base URL" pseudo-item is selected in the provider
    /// list (the last slot, after all real providers).
    fn is_custom_base_url_selected(&self) -> bool {
        self.selected_provider >= ProviderId::ALL.len()
    }

    /// Load the model catalog filtered by the chosen provider. Best-effort:
    /// if the catalog fails to load, returns an empty list and the user can
    /// still type a custom model ID.
    fn load_models(&mut self) {
        match catalog::load_catalog(&self.paths) {
            Ok(catalog) => {
                let provider = self.chosen_provider();
                let mut models: Vec<ModelInfo> = catalog
                    .into_iter()
                    .filter(|m| m.provider == provider)
                    .collect();
                models.sort_by(|a, b| a.name.cmp(&b.name));
                self.models = models;
            }
            Err(_) => {
                self.models = Vec::new();
            }
        }
        // Pre-select the chat model if it matches a catalog entry.
        let chat_model = self
            .config
            .pointer("/llm/routing/chat/model")
            .and_then(|v| v.as_str());
        self.selected_model = chat_model
            .and_then(|id| self.models.iter().position(|m| m.id == id))
            .unwrap_or(0);
        // If no catalog match, default to "custom model ID" mode.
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
        Ok(if self.finished {
            LaunchboardAction::Continue
        } else {
            LaunchboardAction::Quit
        })
    }

    fn run_loop(&mut self, terminal: &mut TuiTerminal) -> Result<()> {
        terminal.draw(|frame| self.draw(frame))?;
        while !self.should_quit && !self.finished && !self.codex_login_requested {
            match crossterm::event::read() {
                Ok(Event::Key(key)) => self.handle_key(key)?,
                Ok(Event::Paste(text)) => self.handle_paste(text),
                Ok(Event::Resize(_, _)) => {}
                Ok(Event::Mouse(_)) => {}
                Ok(_) => {}
                Err(_) => {}
            }
            if !self.should_quit && !self.finished && !self.codex_login_requested {
                terminal.draw(|frame| self.draw(frame))?;
            }
        }
        Ok(())
    }

    // ── Key handling ───────────────────────────────────────────────────

    fn handle_key(&mut self, key: KeyEvent) -> Result<()> {
        if key.kind == KeyEventKind::Release {
            return Ok(());
        }

        // Global bindings.
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return Ok(());
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && key.code == KeyCode::Char('r')
            && self.step == Step::ApiKey
            && !self.chosen_provider().uses_subscription()
        {
            self.show_key = !self.show_key;
            return Ok(());
        }
        if key.modifiers.contains(KeyModifiers::SHIFT) && key.code == KeyCode::Tab {
            self.prev_step();
            return Ok(());
        }
        if key.code == KeyCode::Tab {
            self.next_step();
            return Ok(());
        }

        match self.step {
            Step::Welcome => self.handle_welcome_key(key),
            Step::Provider => self.handle_provider_key(key),
            Step::ApiKey => self.handle_apikey_key(key),
            Step::Model => self.handle_model_key(key),
            Step::ComputerUse => self.handle_computer_key(key),
            Step::Ready => self.handle_ready_key(key),
        }
        Ok(())
    }

    fn handle_paste(&mut self, text: String) {
        match self.step {
            Step::ApiKey if !self.chosen_provider().uses_subscription() => {
                insert_text(&mut self.api_key, &mut self.api_key_cursor, &text)
            }
            Step::Provider if self.base_url_editing => {
                insert_text(&mut self.custom_base_url, &mut self.base_url_cursor, &text)
            }
            Step::Model if self.model_editing => {
                insert_text(&mut self.custom_model_id, &mut self.model_cursor, &text)
            }
            _ => {}
        }
    }

    fn handle_welcome_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => self.next_step(),
            KeyCode::Esc => self.should_quit = true,
            _ => {}
        }
    }

    fn handle_provider_key(&mut self, key: KeyEvent) {
        if self.base_url_editing {
            match key.code {
                KeyCode::Esc => {
                    self.base_url_editing = false;
                }
                KeyCode::Enter => {
                    self.base_url_editing = false;
                    self.next_step();
                }
                KeyCode::Left => move_cursor(&mut self.base_url_cursor, -1, &self.custom_base_url),
                KeyCode::Right => move_cursor(&mut self.base_url_cursor, 1, &self.custom_base_url),
                KeyCode::Home => self.base_url_cursor = 0,
                KeyCode::End => self.base_url_cursor = self.custom_base_url.chars().count(),
                KeyCode::Backspace => {
                    delete_at(&mut self.custom_base_url, &mut self.base_url_cursor, -1)
                }
                KeyCode::Delete => {
                    delete_at(&mut self.custom_base_url, &mut self.base_url_cursor, 0)
                }
                KeyCode::Char(c) => {
                    insert_char(&mut self.custom_base_url, &mut self.base_url_cursor, c)
                }
                _ => {}
            }
            return;
        }

        let total = ProviderId::ALL.len() + 1; // +1 for "Custom base URL"
        match key.code {
            KeyCode::Up => {
                self.selected_provider = self.selected_provider.saturating_sub(1);
            }
            KeyCode::Down => {
                self.selected_provider = (self.selected_provider + 1).min(total - 1);
            }
            KeyCode::Enter => {
                if self.is_custom_base_url_selected() {
                    self.base_url_editing = true;
                } else {
                    self.next_step();
                }
            }
            KeyCode::Esc => self.next_step(),
            _ => {}
        }
    }

    fn handle_apikey_key(&mut self, key: KeyEvent) {
        if self.chosen_provider().uses_subscription() {
            match key.code {
                KeyCode::Enter if self.codex_status.chatgpt_logged_in => self.next_step(),
                KeyCode::Enter => self.codex_login_requested = true,
                KeyCode::Esc => self.next_step(),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.next_step(),
            KeyCode::Enter => self.next_step(),
            KeyCode::Left => move_cursor(&mut self.api_key_cursor, -1, &self.api_key),
            KeyCode::Right => move_cursor(&mut self.api_key_cursor, 1, &self.api_key),
            KeyCode::Home => self.api_key_cursor = 0,
            KeyCode::End => self.api_key_cursor = self.api_key.chars().count(),
            KeyCode::Backspace => delete_at(&mut self.api_key, &mut self.api_key_cursor, -1),
            KeyCode::Delete => delete_at(&mut self.api_key, &mut self.api_key_cursor, 0),
            KeyCode::Char(c) => insert_char(&mut self.api_key, &mut self.api_key_cursor, c),
            _ => {}
        }
    }

    fn handle_model_key(&mut self, key: KeyEvent) {
        if self.model_editing {
            match key.code {
                KeyCode::Esc => {
                    self.model_editing = false;
                }
                KeyCode::Enter => {
                    self.model_editing = false;
                    self.next_step();
                }
                KeyCode::Left => move_cursor(&mut self.model_cursor, -1, &self.custom_model_id),
                KeyCode::Right => move_cursor(&mut self.model_cursor, 1, &self.custom_model_id),
                KeyCode::Home => self.model_cursor = 0,
                KeyCode::End => self.model_cursor = self.custom_model_id.chars().count(),
                KeyCode::Backspace => {
                    delete_at(&mut self.custom_model_id, &mut self.model_cursor, -1)
                }
                KeyCode::Delete => delete_at(&mut self.custom_model_id, &mut self.model_cursor, 0),
                KeyCode::Char(c) => {
                    insert_char(&mut self.custom_model_id, &mut self.model_cursor, c)
                }
                _ => {}
            }
            return;
        }

        let total = self.models.len() + 1; // +1 for "Custom model ID"
        match key.code {
            KeyCode::Up => self.selected_model = self.selected_model.saturating_sub(1),
            KeyCode::Down => {
                self.selected_model = (self.selected_model + 1).min(total.saturating_sub(1))
            }
            KeyCode::Enter => {
                if self.selected_model >= self.models.len() {
                    self.model_editing = true;
                } else {
                    self.custom_model_id = self.models[self.selected_model].id.clone();
                    self.next_step();
                }
            }
            KeyCode::Esc => self.next_step(),
            _ => {}
        }
    }

    fn handle_computer_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                self.add_cua_mcp = !self.add_cua_mcp;
            }
            KeyCode::Enter => {
                if self.cua_detected {
                    self.add_cua_mcp = true;
                }
                self.next_step();
            }
            KeyCode::Esc => self.next_step(),
            _ => {}
        }
    }

    fn handle_ready_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                if let Err(e) = self.write_config() {
                    // Non-fatal: surface the error but let the user proceed to
                    // chat anyway (they can fix the config manually).
                    eprintln!("warning: failed to write config: {e}");
                }
                self.finished = true;
            }
            KeyCode::Esc => {
                // Esc on the final screen = skip writing and proceed.
                self.finished = true;
            }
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

    // ── Rendering ──────────────────────────────────────────────────────

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        // Blank the entire screen.
        frame.render_widget(Clear, area);

        let card = centered_card(area, 72, 24);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // progress
                Constraint::Length(1), // title
                Constraint::Length(1), // spacer
                Constraint::Min(3),    // description
                Constraint::Min(1),    // spacer
                Constraint::Min(8),    // content
                Constraint::Length(1), // spacer
                Constraint::Length(1), // footer hints
            ])
            .split(inner_rect(card, 2, 1));

        self.draw_progress(frame, chunks[0]);
        self.draw_title(frame, chunks[1]);
        self.draw_description(frame, chunks[3]);
        self.draw_content(frame, chunks[5]);
        self.draw_footer(frame, chunks[7]);

        // Card border (drawn last so it floats over the blanked area).
        frame.render_widget(Block::default().borders(Borders::ALL), card);
    }

    fn draw_progress(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let current = self.step.index();
        let total = Step::ALL.len();
        let mut spans: Vec<Span<'static>> = Vec::new();
        for (i, _) in Step::ALL.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(
                    "─",
                    Style::default().fg(if i <= current {
                        Color::Cyan
                    } else {
                        Color::DarkGray
                    }),
                ));
            }
            spans.push(Span::styled(
                if i <= current { "●" } else { "○" },
                Style::default().fg(if i <= current {
                    Color::Cyan
                } else {
                    Color::DarkGray
                }),
            ));
        }
        spans.push(Span::raw(format!("  Step {} of {}", current + 1, total)));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_title(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let line = Line::from(Span::styled(
            self.step.title().to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        frame.render_widget(Paragraph::new(line), area);
    }

    fn draw_description(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let text = match self.step {
            Step::Welcome => format!(
                "Let's get miumiu set up. We'll configure your LLM provider, \
                 authentication, and model. You can change any of these later with \
                 `miumiu setup`.\n\nConfig file: {}",
                self.paths.config
            ),
            Step::Provider => "Choose which LLM provider to use for chat. You can also enter a \
                 custom base URL for self-hosted or proxy endpoints."
                .to_string(),
            Step::ApiKey => {
                let provider = self.chosen_provider();
                if provider.uses_subscription() {
                    "MiuMiu reads your existing Codex ChatGPT session and sends \
                     Responses requests directly. Credentials stay out of MiuMiu \
                     config and storage. Press Enter to connect or continue when \
                     already logged in."
                        .to_string()
                } else {
                    format!(
                        "Paste your API key for {}. You can also set the {} \
                         environment variable instead of entering it here.",
                        provider.as_route_name(),
                        provider.api_key_env_var().unwrap_or("provider API key")
                    )
                }
            }
            Step::Model => "Choose a model for chat. The list is filtered by your chosen \
                 provider. You can also enter a custom model ID (e.g. for \
                 OpenRouter SKUs not in the catalog)."
                .to_string(),
            Step::ComputerUse => {
                if self.cua_detected {
                    "cua-driver was detected. Enable it to let miumiu control \
                     native desktop apps in the background (without stealing \
                     focus)."
                        .to_string()
                } else {
                    "cua-driver was not found. Computer use lets miumiu control \
                     native desktop apps. Install cua-driver to enable it, or \
                     skip this step."
                        .to_string()
                }
            }
            Step::Ready => "Setup complete. Here's what was configured. Press Enter to \
                 start chatting."
                .to_string(),
        };
        let lines: Vec<Line> = wrap_text(&text, width)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, Style::default().fg(Color::Gray))))
            .collect();
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
    }

    fn draw_content(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        match self.step {
            Step::Welcome => self.draw_welcome_content(frame, area),
            Step::Provider => self.draw_provider_content(frame, area),
            Step::ApiKey => self.draw_apikey_content(frame, area),
            Step::Model => self.draw_model_content(frame, area),
            Step::ComputerUse => self.draw_computer_content(frame, area),
            Step::Ready => self.draw_ready_content(frame, area),
        }
    }

    fn draw_welcome_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Press Enter to begin →",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "  Esc to quit",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_provider_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();

        // Real providers.
        for (i, provider) in ProviderId::ALL.iter().enumerate() {
            let selected = i == self.selected_provider;
            let marker = if selected { "●" } else { "○" };
            let auth = provider.api_key_env_var().unwrap_or("ChatGPT subscription");
            let label = format!("{} {}  ({})", marker, provider.as_route_name(), auth);
            let style = if selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                truncate(&format!("  {label}"), width),
                style,
            )));
        }

        // Custom base URL option.
        let custom_idx = ProviderId::ALL.len();
        let selected = self.selected_provider == custom_idx;
        let marker = if selected { "●" } else { "○" };
        let custom_label = if self.custom_base_url.is_empty() {
            format!("{marker} Custom base URL…")
        } else {
            format!("{marker} Custom base URL: {}", self.custom_base_url)
        };
        let style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            truncate(&format!("  {custom_label}"), width),
            style,
        )));

        // If editing the base URL, show the input field.
        if self.base_url_editing {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  Base URL:",
                Style::default().fg(Color::Gray),
            )));
            let input_line = format!("  {}", self.custom_base_url);
            lines.push(Line::from(input_line));
            // Position cursor.
            let cursor_x = area.x
                + 2
                + display_width(
                    &self.custom_base_url
                        [..char_byte_index(&self.custom_base_url, self.base_url_cursor)],
                ) as u16;
            frame.set_cursor_position((cursor_x, area.y + lines.len() as u16 - 1));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_apikey_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        if self.chosen_provider().uses_subscription() {
            self.draw_codex_auth_content(frame, area);
            return;
        }
        let width = area.width.max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(""));

        // The input field.
        let display = if self.show_key {
            self.api_key.clone()
        } else {
            self.api_key.chars().map(|_| '•').collect()
        };
        let field = format!("  Key: {}", display);
        lines.push(Line::from(Span::styled(
            truncate(&field, width),
            Style::default().fg(Color::White),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(
                "  {} (Ctrl+R to {})",
                if self.show_key {
                    "Showing key"
                } else {
                    "Key hidden"
                },
                if self.show_key { "hide" } else { "reveal" }
            ),
            Style::default().fg(Color::DarkGray),
        )));

        frame.render_widget(Paragraph::new(lines), area);

        // Position cursor.
        let cursor_x = area.x
            + 7
            + display_width(&self.api_key[..char_byte_index(&self.api_key, self.api_key_cursor)])
                as u16;
        frame.set_cursor_position((cursor_x, area.y + 2));
    }

    fn draw_codex_auth_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let mut lines = vec![Line::from("")];
        let (status, color) = if self.codex_status.chatgpt_logged_in {
            ("  Connected with ChatGPT".to_string(), Color::Green)
        } else if self.codex_status.binary.is_none() {
            ("  Codex CLI not found".to_string(), Color::Red)
        } else {
            ("  ChatGPT login required".to_string(), Color::Yellow)
        };
        lines.push(Line::from(Span::styled(
            status,
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            format!("  {}", self.codex_status.detail),
            Style::default().fg(Color::DarkGray),
        )));
        if let Some(error) = &self.codex_login_error {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                truncate(&format!("  Login failed: {error}"), area.width as usize),
                Style::default().fg(Color::Red),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            if self.codex_status.chatgpt_logged_in {
                "  Press Enter to continue"
            } else {
                "  Press Enter to run `codex login`"
            },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_model_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();

        if self.models.is_empty() && !self.model_editing {
            lines.push(Line::from(Span::styled(
                "  No catalog models found for this provider.",
                Style::default().fg(Color::Yellow),
            )));
            lines.push(Line::from(Span::styled(
                "  Enter a custom model ID below.",
                Style::default().fg(Color::Gray),
            )));
            lines.push(Line::from(""));
        }

        // Visible models window.
        let visible = (area.height as usize).clamp(1, 8);
        let total = self.models.len() + 1; // +1 for custom
        let start = if self.selected_model >= visible {
            self.selected_model - visible + 1
        } else {
            0
        };
        let end = (start + visible).min(total);

        for i in start..end {
            if i < self.models.len() {
                let m = &self.models[i];
                let selected = i == self.selected_model;
                let marker = if selected { "●" } else { "○" };
                let ctx_k = m.limit.context / 1000;
                let label = format!(
                    "{} {}  {}  {}k ctx",
                    marker,
                    truncate(&m.name, 30),
                    truncate(&m.id, 36),
                    ctx_k
                );
                let style = if selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    truncate(&format!("  {label}"), width),
                    style,
                )));
            } else {
                // "Custom model ID" option.
                let selected = i == self.selected_model;
                let marker = if selected { "●" } else { "○" };
                let label = if self.custom_model_id.is_empty() {
                    format!("{marker} Custom model ID…")
                } else {
                    format!("{marker} Custom model ID: {}", self.custom_model_id)
                };
                let style = if selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    truncate(&format!("  {label}"), width),
                    style,
                )));
            }
        }

        // If editing custom model ID, show input field.
        if self.model_editing {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  Model ID:",
                Style::default().fg(Color::Gray),
            )));
            let input_line = format!("  {}", self.custom_model_id);
            lines.push(Line::from(input_line));
            let cursor_x = area.x
                + 2
                + display_width(
                    &self.custom_model_id
                        [..char_byte_index(&self.custom_model_id, self.model_cursor)],
                ) as u16;
            frame.set_cursor_position((cursor_x, area.y + lines.len() as u16 - 1));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_computer_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(""));

        if self.cua_detected {
            lines.push(Line::from(Span::styled(
                "  ✓ cua-driver detected",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            )));
            if let Some(path) = &self.cua_path {
                lines.push(Line::from(Span::styled(
                    format!("    {}", path.display()),
                    Style::default().fg(Color::DarkGray),
                )));
            }
            lines.push(Line::from(""));
            let marker = if self.add_cua_mcp { "●" } else { "○" };
            let label = format!("{marker} Add cua-driver to MCP config");
            let style = if self.add_cua_mcp {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                truncate(&format!("  {label}"), width),
                style,
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  After setup, grant Accessibility permissions in",
                Style::default().fg(Color::Gray),
            )));
            lines.push(Line::from(Span::styled(
                "  System Settings → Privacy & Security → Accessibility.",
                Style::default().fg(Color::Gray),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "  ✗ cua-driver not found",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "  To install, visit: https://github.com/trycua/cua",
                Style::default().fg(Color::Gray),
            )));
            lines.push(Line::from(Span::styled(
                "  Then re-run `miumiu setup` to enable it.",
                Style::default().fg(Color::Gray),
            )));
        }

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_ready_content(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(""));

        let provider = self.chosen_provider();
        lines.push(Line::from(Span::styled(
            format!("  Provider: {}", provider.as_route_name()),
            Style::default().fg(Color::White),
        )));

        if !self.custom_base_url.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  Base URL: {}", self.custom_base_url),
                Style::default().fg(Color::White),
            )));
        }

        if provider.uses_subscription() {
            lines.push(Line::from(Span::styled(
                format!(
                    "  ChatGPT subscription: {}",
                    if self.codex_status.chatgpt_logged_in {
                        "connected"
                    } else {
                        "not connected"
                    }
                ),
                Style::default().fg(if self.codex_status.chatgpt_logged_in {
                    Color::Green
                } else {
                    Color::Yellow
                }),
            )));
        } else {
            let key_status = if self.api_key.is_empty() {
                "not set (use env var or `miumiu setup`)"
            } else {
                "set"
            };
            lines.push(Line::from(Span::styled(
                format!("  API key: {key_status}"),
                Style::default().fg(if self.api_key.is_empty() {
                    Color::Yellow
                } else {
                    Color::Green
                }),
            )));
        }

        let model_display = if self.custom_model_id.is_empty() {
            "(not set)".to_string()
        } else {
            self.custom_model_id.clone()
        };
        lines.push(Line::from(Span::styled(
            format!("  Model: {model_display}"),
            Style::default().fg(Color::White),
        )));

        let cua_status = if self.add_cua_mcp {
            "enabled"
        } else {
            "skipped"
        };
        lines.push(Line::from(Span::styled(
            format!("  Computer use: {cua_status}"),
            Style::default().fg(if self.add_cua_mcp {
                Color::Green
            } else {
                Color::DarkGray
            }),
        )));

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  Press Enter to start chatting →",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )));

        frame.render_widget(Paragraph::new(lines), area);
    }

    fn draw_footer(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let hints = match self.step {
            Step::Welcome => "Enter: begin  Esc: quit  Ctrl+C: quit",
            Step::Provider if self.base_url_editing => "Enter: save  Esc: cancel  Ctrl+C: quit",
            Step::Provider => "↑/↓: select  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::ApiKey if self.chosen_provider().uses_subscription() => {
                "Enter: connect/continue  Esc: skip  Shift+Tab: back  Ctrl+C: quit"
            }
            Step::ApiKey => {
                "Type or paste key  Enter: next  Esc: skip  Ctrl+R: reveal  Ctrl+C: quit"
            }
            Step::Model if self.model_editing => "Enter: save  Esc: cancel  Ctrl+C: quit",
            Step::Model => "↑/↓: select  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::ComputerUse => "↑/↓: toggle  Enter: next  Esc: skip  Tab: next  Shift+Tab: back",
            Step::Ready => "Enter: start chatting  Esc: skip save  Ctrl+C: quit",
        };
        let line = Line::from(Span::styled(
            hints.to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        frame.render_widget(Paragraph::new(line), area);
    }

    // ── Config read/write ──────────────────────────────────────────────

    /// Write the accumulated setup choices to `config.json`, preserving all
    /// existing config keys that the wizard didn't touch.
    fn write_config(&self) -> Result<()> {
        let mut cfg = self.config.clone();
        let provider = self.chosen_provider();
        let provider_name = provider.as_route_name();

        // Ensure the llm.providers.<name> subtree exists.
        {
            let providers = cfg
                .pointer_mut("/llm/providers")
                .and_then(|v| v.as_object_mut());
            if let Some(providers) = providers {
                let entry = providers
                    .entry(provider_name)
                    .or_insert_with(|| serde_json::json!({}));
                if let Some(obj) = entry.as_object_mut() {
                    if !provider.uses_subscription() && !self.api_key.is_empty() {
                        obj.insert(
                            "apiKey".to_string(),
                            serde_json::Value::String(self.api_key.clone()),
                        );
                    }
                    if !provider.uses_subscription() && !self.custom_base_url.is_empty() {
                        obj.insert(
                            "baseUrl".to_string(),
                            serde_json::Value::String(self.custom_base_url.clone()),
                        );
                    }
                }
            }
        }

        // Update routing for all task types to use the chosen provider+model.
        let model = if self.custom_model_id.is_empty() {
            // Fall back to a sensible default so the config is always valid.
            default_model_for(provider).to_string()
        } else {
            self.custom_model_id.clone()
        };
        {
            let routing = cfg
                .pointer_mut("/llm/routing")
                .and_then(|v| v.as_object_mut());
            if let Some(routing) = routing {
                for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
                    let entry = routing.entry(task).or_insert_with(|| serde_json::json!({}));
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert(
                            "provider".to_string(),
                            serde_json::Value::String(provider_name.to_string()),
                        );
                        obj.insert(
                            "model".to_string(),
                            serde_json::Value::String(model.clone()),
                        );
                    }
                }
            }
        }

        // Optionally add cua-driver MCP server.
        if self.add_cua_mcp {
            if let Some(path) = &self.cua_path {
                let servers = cfg
                    .pointer_mut("/mcp/servers")
                    .and_then(|v| v.as_object_mut());
                if let Some(servers) = servers {
                    let home = std::env::var("HOME").unwrap_or_default();
                    let path_env = std::env::var("PATH").unwrap_or_else(|_| {
                        "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string()
                    });
                    servers.insert(
                        "cua-driver".to_string(),
                        serde_json::json!({
                            "command": path.to_string_lossy(),
                            "args": ["mcp"],
                            "env": {
                                "HOME": home,
                                "PATH": path_env,
                            },
                        }),
                    );
                }
            }
        }

        let json = serde_json::to_string_pretty(&cfg).context("serialize config")?;
        std::fs::write(&self.paths.config, format!("{json}\n")).context("write config file")?;
        Ok(())
    }
}

// ── Free functions ─────────────────────────────────────────────────────

/// Load the existing config as a raw JSON value, falling back to the stub if
/// the file is missing or unreadable.
fn load_config_value(paths: &RuntimePaths) -> serde_json::Value {
    std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(stub_config_json)
}

/// The stub config used when no config file exists yet. Mirrors
/// `runtime::config::stub_config_json()` but as a raw `serde_json::Value`.
fn stub_config_json() -> serde_json::Value {
    serde_json::json!({
        "llm": {
            "providers": {
                "openrouter": { "apiKey": "" }
            },
            "routing": {
                "chat": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                },
                "memory_dream": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "memory_lawyer": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "general": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                }
            }
        },
        "mcp": { "servers": {} },
        "skills": { "roots": [] },
        "plugins": { "paths": [] },
        "workflows": { "paths": [], "tickIntervalSecs": 60 },
        "standingOrders": [],
        "daemon": {
            "port": 3141,
            "maxSessions": 50,
            "sessionIdleTimeoutSecs": 3600,
            "sessionCleanupIntervalSecs": 300
        }
    })
}

/// Returns true if the chat provider is not authenticated.
fn needs_setup(cfg: &serde_json::Value) -> bool {
    needs_setup_with_codex_status(cfg, codex::status().chatgpt_logged_in)
}

fn needs_setup_with_codex_status(cfg: &serde_json::Value, codex_chatgpt_logged_in: bool) -> bool {
    let chat_provider = cfg
        .pointer("/llm/routing/chat/provider")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if chat_provider == ProviderId::Codex.as_route_name() {
        return !codex_chatgpt_logged_in;
    }
    let key_path = format!("/llm/providers/{chat_provider}/apiKey");
    cfg.pointer(&key_path)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
}

/// Detect the cua-driver binary. Checks the standard macOS app bundle path
/// first, then PATH.
fn detect_cua_driver() -> Option<PathBuf> {
    let macos_path = PathBuf::from("/Applications/CuaDriver.app/Contents/MacOS/cua-driver");
    if macos_path.exists() {
        return Some(macos_path);
    }
    // Check PATH.
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("cua-driver");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// A sensible default model for each provider, used when the user didn't pick
/// one (e.g. skipped the model step). Keeps the config valid so the chat can
/// start.
fn default_model_for(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "gpt-5.4",
        ProviderId::Anthropic => "anthropic/claude-sonnet-4-5",
        ProviderId::OpenAi => "openai/gpt-4o",
        ProviderId::OpenRouter => "nvidia/nemotron-3-super-120b-a12b:free",
        ProviderId::DeepSeek => "deepseek/deepseek-chat",
        ProviderId::ZAi => "zai/command-r-plus",
        ProviderId::ZAiAnthropic => "zai/claude-sonnet-4-5",
    }
}

// ── Layout helpers ─────────────────────────────────────────────────────

/// Compute a centered card Rect within `area`, clamped to `area` bounds.
fn centered_card(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let width = area.width.min(max_width);
    let height = area.height.min(max_height);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Shrink a Rect by `(margin_x, margin_y)` on each side.
fn inner_rect(area: Rect, margin_x: u16, margin_y: u16) -> Rect {
    let width = area.width.saturating_sub(margin_x * 2).max(1);
    let height = area.height.saturating_sub(margin_y * 2).max(1);
    Rect {
        x: area.x + margin_x,
        y: area.y + margin_y,
        width,
        height,
    }
}

// ── Text editing helpers ──────────────────────────────────────────────

fn char_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn insert_char(s: &mut String, cursor: &mut usize, c: char) {
    let byte_idx = char_byte_index(s, *cursor);
    s.insert(byte_idx, c);
    *cursor += 1;
}

fn insert_text(s: &mut String, cursor: &mut usize, text: &str) {
    let byte_idx = char_byte_index(s, *cursor);
    let mut inserted = 0;
    for c in text.chars() {
        s.insert(byte_idx + inserted, c);
        inserted += c.len_utf8();
        *cursor += 1;
    }
}

fn move_cursor(cursor: &mut usize, delta: i32, s: &str) {
    let len = s.chars().count() as i32;
    *cursor = ((*cursor as i32) + delta).clamp(0, len) as usize;
}

fn delete_at(s: &mut String, cursor: &mut usize, offset: i32) {
    let len = s.chars().count() as i32;
    let target = (*cursor as i32) + offset;
    if target < 0 || target >= len {
        return;
    }
    let byte_idx = char_byte_index(s, target as usize);
    let next = char_byte_index(s, (target + 1) as usize);
    s.drain(byte_idx..next);
    if offset < 0 {
        *cursor = (*cursor as i32 + offset).max(0) as usize;
    }
}

// ── Public entry points ───────────────────────────────────────────────

/// Desktop and TUI share this check so first-run setup cannot drift.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn config_needs_setup(paths: &RuntimePaths) -> bool {
    needs_setup(&load_config_value(paths))
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn default_model_for_provider(provider: ProviderId) -> &'static str {
    default_model_for(provider)
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn detect_computer_use_driver() -> Option<PathBuf> {
    detect_cua_driver()
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) struct SetupChoices {
    pub provider: ProviderId,
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub add_cua_mcp: bool,
    pub cua_path: Option<PathBuf>,
}

/// Persist first-run wizard choices using the same merge rules as the TUI.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn persist_setup_choices(paths: &RuntimePaths, choices: &SetupChoices) -> Result<()> {
    let board = Launchboard {
        paths: paths.clone(),
        step: Step::Ready,
        config: load_config_value(paths),
        selected_provider: ProviderId::ALL
            .iter()
            .position(|&provider| provider == choices.provider)
            .unwrap_or(0),
        custom_base_url: choices.base_url.clone(),
        base_url_cursor: choices.base_url.chars().count(),
        base_url_editing: false,
        api_key: choices.api_key.clone(),
        api_key_cursor: 0,
        show_key: false,
        codex_status: CodexStatus {
            binary: None,
            chatgpt_logged_in: false,
            detail: String::new(),
        },
        codex_login_requested: false,
        codex_login_error: None,
        models: Vec::new(),
        selected_model: 0,
        custom_model_id: choices.model.clone(),
        model_cursor: 0,
        model_editing: false,
        cua_detected: choices.cua_path.is_some(),
        cua_path: choices.cua_path.clone(),
        add_cua_mcp: choices.add_cua_mcp,
        should_quit: false,
        finished: true,
    };
    board.write_config()
}

/// Run the setup wizard only if the config has no usable API key (first run).
/// Returns `Continue` if the chat should start, `Quit` if the user aborted.
pub(crate) async fn run_if_needed(paths: &RuntimePaths) -> Result<LaunchboardAction> {
    let cfg = load_config_value(paths);
    if !needs_setup(&cfg) {
        return Ok(LaunchboardAction::Continue);
    }
    let mut board = Launchboard::new(paths.clone());
    board.run()
}

/// Run the setup wizard unconditionally (for the `miumiu setup` command).
pub async fn run_setup(paths: &RuntimePaths) -> Result<()> {
    let mut board = Launchboard::new(paths.clone());
    board.run()?;
    Ok(())
}

type TuiTerminal = Terminal<CrosstermBackend<io::Stdout>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_setup_detects_empty_api_key() {
        let cfg = stub_config_json();
        assert!(
            needs_setup(&cfg),
            "stub config with empty apiKey should need setup"
        );
    }

    #[test]
    fn needs_setup_false_with_api_key() {
        let mut cfg = stub_config_json();
        *cfg.pointer_mut("/llm/providers/openrouter/apiKey").unwrap() =
            serde_json::json!("sk-test123");
        assert!(
            !needs_setup(&cfg),
            "config with apiKey should not need setup"
        );
    }

    #[test]
    fn needs_setup_true_when_provider_missing() {
        let cfg = serde_json::json!({
            "llm": {
                "providers": {},
                "routing": {
                    "chat": { "provider": "openai", "model": "gpt-4o" }
                }
            }
        });
        assert!(
            needs_setup(&cfg),
            "missing provider config should need setup"
        );
    }

    #[test]
    fn codex_setup_uses_chatgpt_login_instead_of_api_key() {
        let cfg = serde_json::json!({
            "llm": {
                "providers": {"codex": {}},
                "routing": {
                    "chat": {"provider": "codex", "model": "gpt-5.4"}
                }
            }
        });
        assert!(needs_setup_with_codex_status(&cfg, false));
        assert!(!needs_setup_with_codex_status(&cfg, true));
    }

    #[test]
    fn stub_config_has_expected_structure() {
        let cfg = stub_config_json();
        assert_eq!(
            cfg.pointer("/llm/routing/chat/provider")
                .and_then(|v| v.as_str()),
            Some("openrouter")
        );
        assert_eq!(
            cfg.pointer("/llm/providers/openrouter/apiKey")
                .and_then(|v| v.as_str()),
            Some("")
        );
        assert!(cfg.pointer("/mcp/servers").is_some());
        assert!(cfg.pointer("/plugins/paths").is_some());
        assert!(cfg.get("database").is_none());
    }

    #[test]
    fn write_config_preserves_unrelated_keys() {
        // Build a config with an extra provider and MCP server that the
        // wizard should NOT touch.
        let mut cfg = stub_config_json();
        // Add a second provider.
        cfg.pointer_mut("/llm/providers")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
                "anthropic".to_string(),
                serde_json::json!({ "apiKey": "sk-ant-123" }),
            );
        // Add an unrelated MCP server.
        cfg.pointer_mut("/mcp/servers")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
                "my-server".to_string(),
                serde_json::json!({ "command": "my-cmd", "args": [], "env": {} }),
            );
        // Add a house policy.
        cfg["house"] = serde_json::json!([{ "agent": "main", "domains": ["read"] }]);

        // Simulate the wizard choosing openai + a key + model.
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.json");
        std::fs::write(&config_path, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();

        let paths = RuntimePaths {
            root: tmp.path().to_string_lossy().to_string(),
            config: config_path.to_string_lossy().to_string(),
            state_dir: tmp.path().join("state").to_string_lossy().to_string(),
            runtime_store_dir: tmp
                .path()
                .join("state/runtime")
                .to_string_lossy()
                .to_string(),
            memory_store_dir: tmp
                .path()
                .join("state/memory")
                .to_string_lossy()
                .to_string(),
            data_dir: tmp.path().join("data").to_string_lossy().to_string(),
            plugins_data_dir: tmp
                .path()
                .join("data/plugins")
                .to_string_lossy()
                .to_string(),
            agents_dir: tmp.path().join("agents").to_string_lossy().to_string(),
            run_dir: tmp.path().join("run").to_string_lossy().to_string(),
            pid_file: tmp
                .path()
                .join("run/miumiu.pid")
                .to_string_lossy()
                .to_string(),
            daemon_log: tmp
                .path()
                .join("run/daemon.log")
                .to_string_lossy()
                .to_string(),
            skills_dir: tmp.path().join("skills").to_string_lossy().to_string(),
            workflows_dir: tmp.path().join("workflows").to_string_lossy().to_string(),
            hooks_dir: tmp.path().join("hooks").to_string_lossy().to_string(),
            catalog_dir: tmp.path().join("catalog").to_string_lossy().to_string(),
            catalog: tmp
                .path()
                .join("catalog/catalog.json")
                .to_string_lossy()
                .to_string(),
        };

        let mut board = Launchboard::new(paths);
        board.selected_provider = ProviderId::ALL
            .iter()
            .position(|&p| p == ProviderId::OpenAi)
            .unwrap();
        board.api_key = "sk-openai-456".to_string();
        board.custom_model_id = "openai/gpt-4o".to_string();
        board.add_cua_mcp = false;
        board.write_config().unwrap();

        // Read back and verify.
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();

        // The chosen provider/key/model were written.
        assert_eq!(
            written
                .pointer("/llm/providers/openai/apiKey")
                .and_then(|v| v.as_str()),
            Some("sk-openai-456")
        );
        assert_eq!(
            written
                .pointer("/llm/routing/chat/provider")
                .and_then(|v| v.as_str()),
            Some("openai")
        );
        assert_eq!(
            written
                .pointer("/llm/routing/chat/model")
                .and_then(|v| v.as_str()),
            Some("openai/gpt-4o")
        );
        // All four task routes were updated.
        for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
            assert_eq!(
                written
                    .pointer(&format!("/llm/routing/{task}/provider"))
                    .and_then(|v| v.as_str()),
                Some("openai"),
                "task route {task} should be updated"
            );
        }
        // The unrelated anthropic provider survived.
        assert_eq!(
            written
                .pointer("/llm/providers/anthropic/apiKey")
                .and_then(|v| v.as_str()),
            Some("sk-ant-123"),
            "unrelated anthropic provider should be preserved"
        );
        // The unrelated MCP server survived.
        assert_eq!(
            written
                .pointer("/mcp/servers/my-server/command")
                .and_then(|v| v.as_str()),
            Some("my-cmd"),
            "unrelated MCP server should be preserved"
        );
        // The house policy survived.
        assert!(written.pointer("/house").is_some());
    }

    #[test]
    fn write_config_uses_default_model_when_none_chosen() {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.json");
        std::fs::write(
            &config_path,
            serde_json::to_string_pretty(&stub_config_json()).unwrap(),
        )
        .unwrap();

        let paths = RuntimePaths {
            root: tmp.path().to_string_lossy().to_string(),
            config: config_path.to_string_lossy().to_string(),
            state_dir: tmp.path().join("state").to_string_lossy().to_string(),
            runtime_store_dir: tmp
                .path()
                .join("state/runtime")
                .to_string_lossy()
                .to_string(),
            memory_store_dir: tmp
                .path()
                .join("state/memory")
                .to_string_lossy()
                .to_string(),
            data_dir: tmp.path().join("data").to_string_lossy().to_string(),
            plugins_data_dir: tmp
                .path()
                .join("data/plugins")
                .to_string_lossy()
                .to_string(),
            agents_dir: tmp.path().join("agents").to_string_lossy().to_string(),
            run_dir: tmp.path().join("run").to_string_lossy().to_string(),
            pid_file: tmp
                .path()
                .join("run/miumiu.pid")
                .to_string_lossy()
                .to_string(),
            daemon_log: tmp
                .path()
                .join("run/daemon.log")
                .to_string_lossy()
                .to_string(),
            skills_dir: tmp.path().join("skills").to_string_lossy().to_string(),
            workflows_dir: tmp.path().join("workflows").to_string_lossy().to_string(),
            hooks_dir: tmp.path().join("hooks").to_string_lossy().to_string(),
            catalog_dir: tmp.path().join("catalog").to_string_lossy().to_string(),
            catalog: tmp
                .path()
                .join("catalog/catalog.json")
                .to_string_lossy()
                .to_string(),
        };

        let mut board = Launchboard::new(paths);
        board.selected_provider = ProviderId::ALL
            .iter()
            .position(|&p| p == ProviderId::Anthropic)
            .unwrap();
        board.api_key = "sk-ant-999".to_string();
        board.custom_model_id = String::new(); // no model chosen
        board.write_config().unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();

        // Default model for the provider should be used.
        assert_eq!(
            written
                .pointer("/llm/routing/chat/model")
                .and_then(|v| v.as_str()),
            Some(default_model_for(ProviderId::Anthropic)),
            "default model should be used when none chosen"
        );
    }

    #[test]
    fn write_config_routes_codex_without_storing_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_string_pretty(&stub_config_json()).unwrap(),
        )
        .unwrap();

        let mut board = Launchboard::new(paths.clone());
        board.selected_provider = ProviderId::ALL
            .iter()
            .position(|&p| p == ProviderId::Codex)
            .unwrap();
        board.api_key = "must-not-be-written".to_string();
        board.custom_model_id = "gpt-5.4".to_string();
        board.write_config().unwrap();

        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        assert_eq!(
            written
                .pointer("/llm/routing/chat/provider")
                .and_then(|v| v.as_str()),
            Some("codex")
        );
        assert_eq!(
            written
                .pointer("/llm/routing/chat/model")
                .and_then(|v| v.as_str()),
            Some("gpt-5.4")
        );
        assert!(
            written.pointer("/llm/providers/codex/apiKey").is_none(),
            "Codex subscription credentials must remain owned by Codex"
        );
    }

    #[test]
    fn text_editing_helpers() {
        let mut s = "hello".to_string();
        let mut cursor = 5;
        insert_char(&mut s, &mut cursor, '!');
        assert_eq!(s, "hello!");
        assert_eq!(cursor, 6);

        move_cursor(&mut cursor, -2, &s);
        assert_eq!(cursor, 4);
        // Delete the char before the cursor (index 3, the second 'l').
        delete_at(&mut s, &mut cursor, -1);
        assert_eq!(s, "helo!");
        assert_eq!(cursor, 3);

        let mut s2 = String::new();
        let mut cursor2 = 0;
        insert_text(&mut s2, &mut cursor2, "abc");
        assert_eq!(s2, "abc");
        assert_eq!(cursor2, 3);
    }

    #[test]
    fn centered_card_fits_in_small_terminal() {
        let area = Rect::new(0, 0, 40, 20);
        let card = centered_card(area, 72, 24);
        assert!(card.width <= area.width);
        assert!(card.height <= area.height);
        assert!(card.x >= area.x);
        assert!(card.y >= area.y);
    }
}
