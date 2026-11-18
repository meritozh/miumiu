use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::llm::registry::KeySource;
use crate::runtime::conversation::{ConversationItemContent, ConversationStatus, NoticeLevel};
use crate::runtime::task_broker::{TaskInfo, TaskKind, TaskStatus};

use super::markdown::markdown_lines;
use super::state::{
    ChatTuiApp, ConversationBlockLayout, ConversationHit, FocusPane, ProviderSummary,
    FILE_MAX_VISIBLE, MAX_COMPOSER_INPUT_ROWS, RIGHT_PANEL_WIDTH, SESSION_MAX_VISIBLE,
    SLASH_MAX_VISIBLE,
};
use super::support::{display_width, truncate};
use super::theme::THEME;
use super::timeline::{build_timeline, MessageRole, TimelineBlock, TimelineBlockKind};

const INPUT_PROMPT: &str = "❯ ";
const MIN_SPLIT_DETAILS_WIDTH: u16 = RIGHT_PANEL_WIDTH + 32;
const TRANSCRIPT_HORIZONTAL_PADDING: u16 = 2;

struct ComposerLayout {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_col: usize,
}

impl ChatTuiApp {
    pub(super) fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let viewport = frame.area();
        frame.render_widget(Block::default().style(THEME.canvas()), viewport);
        if viewport.width < 4 || viewport.height < 4 {
            self.layout = Default::default();
            frame.render_widget(
                Paragraph::new(fit_width(" miumiu", viewport.width as usize)).style(THEME.canvas()),
                viewport,
            );
            return;
        }

        let composer_width = viewport.width.saturating_sub(6).max(1) as usize;
        let (composer_text, composer_cursor) = if self.session_picker_open {
            (
                self.session_picker_query.as_str(),
                self.session_picker_query.chars().count(),
            )
        } else {
            (self.input.as_str(), self.cursor)
        };
        let composer = composer_layout(composer_text, composer_cursor, composer_width);
        let desired_composer_height =
            composer.lines.len().clamp(1, MAX_COMPOSER_INPUT_ROWS) as u16 + 2;
        let composer_height = desired_composer_height
            .max(3)
            .min(viewport.height.saturating_sub(4).max(3));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(2), // identity + context dock
                Constraint::Min(3),    // conversation (+ optional right panel)
                Constraint::Length(composer_height),
            ])
            .split(viewport);

        // Middle row: conversation fills the full width when the right panel
        // is collapsed; otherwise it shares the space with the panel.
        let narrow_details = self.panel_visible && viewport.width < MIN_SPLIT_DETAILS_WIDTH;
        let middle = if self.panel_visible && !narrow_details {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Min(30), Constraint::Length(RIGHT_PANEL_WIDTH)])
                .split(chunks[1])
        } else {
            Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(100)])
                .split(chunks[1])
        };

        self.layout.conversation = if narrow_details {
            Rect::default()
        } else {
            middle[0]
        };
        self.layout.right_panel = if narrow_details {
            chunks[1]
        } else if self.panel_visible {
            middle[1]
        } else {
            Rect::default()
        };
        self.layout.input = chunks[2];

        self.draw_status(frame, chunks[0]);
        if narrow_details {
            self.draw_compact_details(frame, chunks[1]);
        } else {
            self.draw_conversation(frame, middle[0]);
        }
        if self.panel_visible && !narrow_details {
            self.draw_right_panel(frame, middle[1]);
        }
        self.draw_input(frame, chunks[2]);
        if self.detail_overlay.is_some() {
            self.draw_detail_overlay(frame, viewport);
        } else {
            self.layout.detail_overlay = Rect::default();
        }
    }

    /// Two-line identity and action dock with compact fallbacks.
    fn draw_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let skill = self.active_skill.as_deref().unwrap_or("none");
        let agent = self.active_agent.as_deref().unwrap_or("main");
        let model = self
            .active_chat_model()
            .unwrap_or_else(|| "none".to_string());
        let status = if self.pending { "working" } else { "ready" };
        let harness = self
            .harness
            .latest
            .as_ref()
            .map(|run| format!(" · {} · {}", run.executor().unwrap_or("routing"), run.phase))
            .unwrap_or_default();
        let marker = if self.pending { "◆" } else { "◇" };
        let status_color = if self.pending {
            THEME.live
        } else {
            THEME.text_muted
        };
        let work = self
            .work_summary()
            .map(|summary| format!("  ·  {summary}"))
            .unwrap_or_default();
        let full_context = format!(
            "{marker} {status}{harness}{work}  ·  {model}  ·  {agent}  ·  {skill}  ·  {}",
            short_id(self.active_session.as_str())
        );
        let model_context = format!(
            "{marker} {status}{harness}{work}  ·  {model}  ·  {}",
            short_id(self.active_session.as_str())
        );
        let compact_context = format!("{marker} {status}{harness}{work}  ·  {model}");
        let width = area.width as usize;
        let shortcuts = self.action_dock(width.saturating_sub(2));
        let brand = " miumiu";
        let context = [full_context, model_context, compact_context]
            .into_iter()
            .find(|context| display_width(brand) + display_width(context) + 2 <= width)
            .unwrap_or_else(|| format!("{marker} {status}"));

        let context_width = width.saturating_sub(display_width(brand) + 1);
        let context = self
            .harness
            .draft_preview(&self.conversation)
            .unwrap_or(context);
        let context = fit_width(&context, context_width);
        let top = Line::from(vec![
            Span::styled(
                brand,
                Style::default().fg(THEME.user).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(context, Style::default().fg(status_color)),
        ]);
        let bottom = Line::from(Span::styled(
            fit_width(&shortcuts, width.saturating_sub(2)),
            THEME.muted(),
        ));
        frame.render_widget(Paragraph::new(vec![top, bottom]), area);
    }

    fn action_dock(&self, width: usize) -> String {
        let now = std::time::Instant::now();
        if self
            .quit_armed_until
            .is_some_and(|deadline| deadline >= now)
        {
            return fit_choice(
                &[
                    " Enter confirm quit  ·  any other key cancels",
                    " Enter confirm quit",
                ],
                width,
            );
        }
        if self
            .clear_armed_until
            .is_some_and(|deadline| deadline >= now)
        {
            return fit_choice(
                &[
                    " Enter confirm clear  ·  any other key cancels",
                    " Enter confirm clear",
                ],
                width,
            );
        }
        if self.session_picker_open {
            return fit_choice(
                &[
                    " ↑↓ choose  Enter open  Esc close",
                    " Enter open  Esc close",
                ],
                width,
            );
        }
        if self.detail_overlay.is_some() {
            return fit_choice(
                &[
                    " ↑↓ scroll  PgUp/PgDn jump  Esc close",
                    " ↑↓ scroll  Esc close",
                ],
                width,
            );
        }
        if self.slash_popup_visible() || self.file_popup_visible() {
            return fit_choice(
                &[
                    " ↑↓ choose  Tab complete  Enter apply  Esc close",
                    " ↑↓ choose  Enter apply  Esc close",
                    " Enter apply  Esc close",
                ],
                width,
            );
        }
        let choices: &[&str] = match self.focus {
            FocusPane::Conversation => &[
                " ↑↓ navigate  Enter expand  d inspect  End latest  Tab input",
                " ↑↓ navigate  Enter expand  Tab input",
                " Enter expand  Tab input",
            ],
            FocusPane::RightPanel => &[
                " ↑↓ scroll  Tab conversation  ^B close",
                " ↑↓ scroll  Tab conversation",
            ],
            FocusPane::Input if self.pending => &[
                " Esc abort  Shift+Enter newline  ^P actions  ^B runtime",
                " Esc abort  ^P actions  ^B runtime",
                " Esc abort  ^P actions",
            ],
            FocusPane::Input => &[
                " Enter send  Shift+Enter newline  ^P actions  ^B runtime",
                " Enter send  ^P actions  ^B runtime",
                " Enter send  ^P actions",
            ],
        };
        fit_choice(choices, width)
    }

    fn work_summary(&self) -> Option<String> {
        let task_count = self
            .tasks
            .iter()
            .filter(|task| matches!(task.status, TaskStatus::Pending | TaskStatus::Running))
            .count();
        let agent_count = self
            .sub_agents
            .iter()
            .filter(|agent| {
                matches!(
                    agent.status,
                    SubAgentStatus::Spawning | SubAgentStatus::Running
                )
            })
            .count();
        let mut parts = Vec::new();
        if task_count > 0 {
            parts.push(format!(
                "{task_count} task{}",
                if task_count == 1 { "" } else { "s" }
            ));
        }
        if agent_count > 0 {
            parts.push(format!(
                "{agent_count} agent{}",
                if agent_count == 1 { "" } else { "s" }
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn draw_conversation(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let content_width = area.width.saturating_sub(TRANSCRIPT_HORIZONTAL_PADDING * 2) as usize;
        let content_height = area.height as usize;
        let blocks = build_timeline(&self.conversation);
        if self
            .selected_block
            .as_ref()
            .is_none_or(|selected| !blocks.iter().any(|block| block.key == *selected))
        {
            self.selected_block = blocks.last().map(|block| block.key.clone());
        }

        let mut rendered = Vec::with_capacity(blocks.len());
        let mut layouts = Vec::with_capacity(blocks.len());
        let mut line_offset = 0;
        for block in &blocks {
            let expanded = block.expanded(
                &self.expansion_overrides,
                self.all_operational_expanded,
                self.thinking_visible,
            );
            let selected = self.selected_block.as_deref() == Some(block.key.as_str())
                && self.focus == FocusPane::Conversation;
            let lines = render_timeline_block(block, content_width, expanded, selected);
            layouts.push(ConversationBlockLayout {
                key: block.key.clone(),
                start_line: line_offset,
                line_count: lines.len(),
            });
            line_offset += lines.len();
            rendered.extend(lines);
        }
        let total_lines = rendered.len();

        let max_scroll = total_lines.saturating_sub(content_height);
        self.conversation_max_scroll = max_scroll;

        let mut scroll = if self.follow_latest {
            max_scroll
        } else {
            self.conversation_scroll.min(max_scroll)
        };
        if self.selection_needs_reveal && !self.follow_latest {
            if let Some(selected) = self
                .selected_block
                .as_deref()
                .and_then(|selected| layouts.iter().find(|layout| layout.key == selected))
            {
                if selected.start_line < scroll {
                    scroll = selected.start_line;
                } else if selected.start_line + selected.line_count > scroll + content_height {
                    scroll = (selected.start_line + selected.line_count)
                        .saturating_sub(content_height)
                        .min(max_scroll);
                }
            }
        }
        self.selection_needs_reveal = false;
        self.conversation_scroll = scroll;
        self.conversation_block_layouts = layouts;
        self.conversation_hits = self
            .conversation_block_layouts
            .iter()
            .filter_map(|layout| {
                let relative = layout.start_line.checked_sub(scroll)?;
                if relative >= content_height {
                    return None;
                }
                Some(ConversationHit {
                    row: area.y.saturating_add(relative as u16),
                    key: layout.key.clone(),
                })
            })
            .collect();

        let visible = rendered
            .into_iter()
            .skip(scroll)
            .take(content_height)
            .collect::<Vec<_>>();

        let visible = if visible.is_empty() {
            vec![Line::from(Span::styled(
                "Start with a message, / for actions, or @ to add context.",
                THEME.muted(),
            ))]
        } else {
            visible
        };
        let widget = Paragraph::new(Text::from(visible))
            .style(THEME.canvas())
            .block(
                Block::default()
                    .style(THEME.canvas())
                    .padding(Padding::horizontal(TRANSCRIPT_HORIZONTAL_PADDING)),
            );
        frame.render_widget(widget, area);
    }

    fn draw_right_panel(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        self.draw_runtime_outline(frame, area);
    }

    fn draw_compact_details(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        self.draw_runtime_outline(frame, area);
    }

    fn draw_runtime_outline(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let mut lines = Vec::new();
        for (title, section) in [
            ("agents", sub_agents_lines(&self.sub_agents)),
            ("tasks", tasks_lines(&self.tasks)),
            ("providers", providers_lines(&self.providers)),
            ("recent", activity_lines(&self.activity)),
        ] {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                title,
                Style::default().fg(THEME.user).add_modifier(Modifier::BOLD),
            )));
            lines.extend(section);
        }

        let content_height = area.height.saturating_sub(2) as usize;
        let max_scroll = lines.len().saturating_sub(content_height);
        let visible = lines
            .into_iter()
            .skip(self.right_panel_scroll.min(max_scroll))
            .take(content_height)
            .collect::<Vec<_>>();
        let focused = self.focus == FocusPane::RightPanel;
        let title = if focused {
            " runtime • "
        } else {
            " runtime "
        };
        let widget = Paragraph::new(Text::from(visible))
            .style(Style::default().fg(THEME.text).bg(THEME.surface))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(THEME.composer(focused))
                    .style(Style::default().bg(THEME.surface))
                    .title(title)
                    .padding(Padding::horizontal(1)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    /// Input composer with a prompt glyph, contextual border hint, and the
    /// hardware cursor positioned under the actual insertion point.
    fn draw_input(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = if self.session_picker_open {
            " conversations "
        } else if self.model_popup_visible() {
            " model "
        } else if self.input.trim_start().starts_with('!') {
            " shell "
        } else {
            " prompt "
        };

        let hint = if self.session_picker_open {
            "type to filter · ↑↓ choose · Enter open · Esc close"
        } else if self.model_popup_visible() {
            "type to filter · ↑↓ choose · Enter switch · Esc close"
        } else if self.file_popup_visible() {
            "↑↓ choose · Tab complete · Enter attach"
        } else if self.input.trim_start().starts_with('/') {
            "↑↓ choose · Tab complete · Enter run"
        } else if self.pending {
            "draft preserved · Esc abort"
        } else if self.input.trim_start().starts_with('!') {
            "Enter run in workspace"
        } else if self.input.contains('@') {
            "@agent route · @path attach"
        } else {
            "/ actions · @ context · ! shell"
        };

        let body_width = area.width.saturating_sub(6).max(1) as usize;
        let (composer_text, composer_cursor) = if self.session_picker_open {
            (
                self.session_picker_query.as_str(),
                self.session_picker_query.chars().count(),
            )
        } else {
            (self.input.as_str(), self.cursor)
        };
        let composer = composer_layout(composer_text, composer_cursor, body_width);
        let input_height = area.height.saturating_sub(2).max(1) as usize;
        let start = composer
            .cursor_row
            .saturating_sub(input_height.saturating_sub(1))
            .min(composer.lines.len().saturating_sub(input_height));
        let lines = composer
            .lines
            .iter()
            .enumerate()
            .skip(start)
            .take(input_height)
            .map(|(index, line)| {
                let prompt = if index == 0 { INPUT_PROMPT } else { "  " };
                Line::from(format!("{prompt}{line}"))
            })
            .collect::<Vec<_>>();

        let focused = self.focus == FocusPane::Input;
        let surface = if focused {
            THEME.surface_active
        } else {
            THEME.surface
        };
        let hint = fit_width(hint, area.width.saturating_sub(6) as usize);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(THEME.composer(focused))
            .style(Style::default().bg(surface))
            .padding(Padding::horizontal(1))
            .title(Span::styled(title, THEME.label()))
            .title_bottom(Line::from(Span::styled(hint, THEME.muted())).right_aligned());
        let widget = Paragraph::new(Text::from(lines))
            .style(Style::default().fg(THEME.text_soft).bg(surface))
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);

        let prompt_width = display_width(INPUT_PROMPT);
        let cursor_col = 2 + prompt_width + composer.cursor_col;
        let max_col = (area.x + area.width).saturating_sub(3);
        let cursor_x = (area.x + cursor_col as u16).min(max_col);
        let cursor_y = area.y + 1 + composer.cursor_row.saturating_sub(start) as u16;

        if self.focus == FocusPane::Input && self.detail_overlay.is_none() {
            frame.set_cursor_position((cursor_x, cursor_y));
        }

        // Completion overlays are drawn last so they float above the input.
        self.layout.slash_popup = Rect::default();
        self.layout.session_popup = Rect::default();
        if self.session_picker_open {
            self.draw_session_popup(frame, area);
        } else if self.slash_popup_visible() {
            self.draw_slash_popup(frame, area);
        } else if self.file_popup_visible() {
            self.draw_file_popup(frame, area);
        }
    }

    fn draw_detail_overlay(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let width = area.width.saturating_mul(9) / 10;
        let height = area.height.saturating_mul(4) / 5;
        let overlay = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        self.layout.detail_overlay = overlay;

        let Some(detail) = self.detail_overlay.as_mut() else {
            return;
        };
        let content_width = overlay.width.saturating_sub(4) as usize;
        let content_height = overlay.height.saturating_sub(2) as usize;
        let lines = markdown_lines(&detail.body, content_width, Style::default());
        detail.max_scroll = lines.len().saturating_sub(content_height);
        detail.scroll = detail.scroll.min(detail.max_scroll);
        let visible = lines
            .into_iter()
            .skip(detail.scroll)
            .take(content_height)
            .collect::<Vec<_>>();
        let title = fit_width(
            &format!("Detail  {}  Esc close", inert_inline(&detail.title)),
            overlay.width.saturating_sub(4) as usize,
        );
        let widget = Paragraph::new(Text::from(visible))
            .style(Style::default().fg(THEME.text).bg(THEME.surface))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(THEME.border_active))
                    .style(Style::default().bg(THEME.surface))
                    .title(title)
                    .padding(Padding::horizontal(1)),
            );
        frame.render_widget(Clear, overlay);
        frame.render_widget(widget, overlay);
    }
}

fn render_timeline_block(
    block: &TimelineBlock,
    width: usize,
    expanded: bool,
    selected: bool,
) -> Vec<Line<'static>> {
    let body_width = width.saturating_sub(2).max(1);
    let mut lines = Vec::new();
    match &block.kind {
        TimelineBlockKind::Message { role, text } => {
            let (label, accent) = match role {
                MessageRole::User => ("you", THEME.user),
                MessageRole::Assistant => ("miumiu", THEME.assistant),
            };
            lines.push(header_line(
                label, accent, None, false, expanded, selected, width,
            ));
            let body = if text.is_empty() && block.status == ConversationStatus::Running {
                vec![Line::from(Span::styled("Thinking…", THEME.muted()))]
            } else {
                markdown_lines(text, body_width, Style::default())
            };
            lines.extend(indent_lines(body, "  ", Style::default()));
        }
        TimelineBlockKind::Activity { items } => {
            lines.push(header_line(
                &block.summary(),
                status_color(block.status),
                Some(block.status),
                true,
                expanded,
                selected,
                width,
            ));
            if expanded {
                for item in items {
                    match &item.content {
                        ConversationItemContent::Reasoning { text } => {
                            lines.push(Line::from(Span::styled(
                                format!("  {} thinking", status_glyph(item.status)),
                                Style::default()
                                    .fg(status_color(item.status))
                                    .add_modifier(Modifier::ITALIC),
                            )));
                            let preview = preview_text(text, 5);
                            let body = markdown_lines(
                                &preview,
                                width.saturating_sub(4).max(1),
                                Style::default()
                                    .fg(THEME.text_muted)
                                    .add_modifier(Modifier::ITALIC),
                            );
                            lines.extend(indent_lines(body, "    ", Style::default()));
                        }
                        ConversationItemContent::ToolCall { summary, .. } => {
                            let preview = preview_text(summary, 5);
                            let body = markdown_lines(
                                &preview,
                                width.saturating_sub(5).max(1),
                                Style::default().fg(status_color(item.status)),
                            );
                            lines.extend(indent_lines(
                                body,
                                &format!("  {} ", status_glyph(item.status)),
                                Style::default().fg(status_color(item.status)),
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
        TimelineBlockKind::Command { output, .. } => {
            lines.push(header_line(
                &block.summary(),
                status_color(block.status),
                Some(block.status),
                true,
                expanded,
                selected,
                width,
            ));
            if expanded {
                let preview = preview_text(output, 25);
                let body = markdown_lines(
                    &format!("```text\n{}\n```", neutralize_fence(&preview)),
                    body_width,
                    Style::default(),
                );
                lines.extend(indent_lines(body, "  ", Style::default()));
            }
        }
        TimelineBlockKind::Workflow { output, .. } => {
            lines.push(header_line(
                &block.summary(),
                status_color(block.status),
                Some(block.status),
                true,
                expanded,
                selected,
                width,
            ));
            if expanded {
                let output =
                    serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string());
                let preview = preview_text(&output, 25);
                let body = markdown_lines(
                    &format!("```json\n{}\n```", neutralize_fence(&preview)),
                    body_width,
                    Style::default(),
                );
                lines.extend(indent_lines(body, "  ", Style::default()));
            }
        }
        TimelineBlockKind::Notice { level, text } => {
            let color = match level {
                NoticeLevel::Info => THEME.info,
                NoticeLevel::Warning => THEME.warning,
                NoticeLevel::Error => THEME.error,
            };
            lines.push(header_line(
                &block.summary(),
                color,
                None,
                block.is_collapsible(),
                expanded,
                selected,
                width,
            ));
            if expanded && text.lines().count() > 1 {
                let body = markdown_lines(text, body_width, Style::default().fg(color));
                lines.extend(indent_lines(body, "  ", Style::default()));
            }
        }
        TimelineBlockKind::TurnError { text } => {
            lines.push(header_line(
                "Turn failed",
                THEME.error,
                Some(block.status),
                false,
                true,
                selected,
                width,
            ));
            let body = markdown_lines(text, body_width, Style::default().fg(THEME.error));
            lines.extend(indent_lines(body, "  ", Style::default()));
        }
    }
    lines.push(Line::default());
    lines
}

fn header_line(
    title: &str,
    accent: Color,
    status: Option<ConversationStatus>,
    collapsible: bool,
    expanded: bool,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let disclosure = if collapsible {
        if expanded {
            "▾ "
        } else {
            "▸ "
        }
    } else {
        "  "
    };
    let status_text = status
        .map(|status| format!("{} ", status_glyph(status)))
        .unwrap_or_default();
    let fixed_width = display_width(disclosure) + display_width(&status_text);
    let title = fit_width(&inert_inline(title), width.saturating_sub(fixed_width));
    let used = fixed_width + display_width(&title);
    let background = selected.then_some(THEME.surface_active);
    let selected_style = |style: Style| match background {
        Some(background) => style.bg(background),
        None => style,
    };
    Line::from(vec![
        Span::styled(disclosure.to_string(), selected_style(THEME.muted())),
        Span::styled(
            status_text,
            selected_style(Style::default().fg(status.map_or(accent, status_color))),
        ),
        Span::styled(
            title,
            selected_style(
                Style::default()
                    .fg(if selected { THEME.text_soft } else { accent })
                    .add_modifier(Modifier::BOLD),
            ),
        ),
        Span::styled(
            " ".repeat(width.saturating_sub(used)),
            selected_style(Style::default()),
        ),
    ])
}

fn indent_lines(
    lines: Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .map(|line| {
            let mut spans = Vec::with_capacity(line.spans.len() + 1);
            spans.push(Span::styled(prefix.to_string(), prefix_style));
            spans.extend(line.spans);
            Line::from(spans)
        })
        .collect()
}

fn preview_text(text: &str, edge_lines: usize) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    if lines.len() <= edge_lines.saturating_mul(2) {
        return text.to_string();
    }
    let omitted = lines.len().saturating_sub(edge_lines * 2);
    let mut preview = lines[..edge_lines].to_vec();
    let marker = format!("... {omitted} lines omitted ...");
    preview.push(&marker);
    preview.extend_from_slice(&lines[lines.len() - edge_lines..]);
    preview.join("\n")
}

fn neutralize_fence(text: &str) -> String {
    text.replace("```", "`` `")
}

fn inert_inline(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\u{1b}' => output.push_str("^["),
            character if character.is_control() => output.push(' '),
            character => output.push(character),
        }
    }
    output
}

fn status_color(status: ConversationStatus) -> Color {
    THEME.status(status)
}

fn status_glyph(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Running => "◆",
        ConversationStatus::Completed => "✓",
        ConversationStatus::Failed => "×",
        ConversationStatus::Cancelled => "−",
        ConversationStatus::Interrupted => "−",
    }
}

fn composer_layout(input: &str, cursor: usize, width: usize) -> ComposerLayout {
    let width = width.max(1);
    let characters = input.chars().collect::<Vec<_>>();
    let cursor = cursor.min(characters.len());
    let mut lines = vec![String::new()];
    let mut row = 0;
    let mut column = 0;
    let mut cursor_row = 0;
    let mut cursor_col = 0;

    for (index, character) in characters.iter().copied().enumerate() {
        if character == '\n' {
            if index == cursor {
                cursor_row = row;
                cursor_col = column;
            }
            lines.push(String::new());
            row += 1;
            column = 0;
            continue;
        }

        let character_width = display_width(&character.to_string());
        if column > 0 && column + character_width > width {
            lines.push(String::new());
            row += 1;
            column = 0;
        }
        if index == cursor {
            cursor_row = row;
            cursor_col = column;
        }
        lines[row].push(character);
        column += character_width;
    }

    if cursor == characters.len() {
        if column >= width && !lines[row].is_empty() {
            lines.push(String::new());
            row += 1;
            column = 0;
        }
        cursor_row = row;
        cursor_col = column;
    }

    ComposerLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

fn fit_width(text: &str, width: usize) -> String {
    let mut result = String::new();
    let mut used = 0;
    for character in text.chars() {
        let character_width = display_width(&character.to_string());
        if used + character_width > width {
            break;
        }
        result.push(character);
        used += character_width;
    }
    result
}

fn fit_choice(choices: &[&str], width: usize) -> String {
    choices
        .iter()
        .find(|choice| display_width(choice) <= width)
        .unwrap_or_else(|| choices.last().expect("action choices cannot be empty"))
        .to_string()
}

fn popup_space(viewport: Rect, input_area: Rect, max_width: u16) -> Option<(u16, u16, u16, u16)> {
    if viewport.width == 0 || viewport.height == 0 || input_area.width == 0 {
        return None;
    }
    let right = viewport.right();
    let bottom = viewport.bottom();
    let x = input_area.x.max(viewport.x);
    if x >= right {
        return None;
    }
    let width = input_area.width.min(max_width).min(right - x);
    let anchor_y = input_area.y.max(viewport.y).min(bottom.saturating_sub(1));
    let max_height = anchor_y.saturating_sub(viewport.y).saturating_add(1);
    (width > 0).then_some((x, anchor_y, width, max_height))
}

impl ChatTuiApp {
    fn draw_session_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.session_picker_matches.len();
        let Some((popup_x, anchor_y, popup_width, max_height)) =
            popup_space(frame.area(), input_area, u16::MAX)
        else {
            self.layout.session_popup = Rect::default();
            return;
        };
        let minimum_height = if total == 0 { 3 } else { 4 };
        if max_height < minimum_height {
            self.layout.session_popup = Rect::default();
            return;
        }
        let available = usize::from(max_height.saturating_sub(2) / 2);
        let visible_count = total.min(SESSION_MAX_VISIBLE).min(available);

        if total > 0 {
            if self.session_picker_selected < self.session_picker_scroll {
                self.session_picker_scroll = self.session_picker_selected;
            } else if self.session_picker_selected
                >= self.session_picker_scroll + visible_count.max(1)
            {
                self.session_picker_scroll =
                    self.session_picker_selected - visible_count.max(1) + 1;
            }
            self.session_picker_scroll = self
                .session_picker_scroll
                .min(total.saturating_sub(visible_count));
        } else {
            self.session_picker_scroll = 0;
        }

        let content_rows = if total == 0 {
            1
        } else {
            visible_count.saturating_mul(2)
        };
        let popup_height = content_rows as u16 + 2;
        let popup_y = anchor_y + 1 - popup_height;
        let popup_area = Rect {
            x: popup_x,
            y: popup_y,
            width: popup_width,
            height: popup_height,
        };
        self.layout.session_popup = popup_area;

        let content_width = popup_area.width.saturating_sub(2) as usize;
        let mut lines = Vec::with_capacity(content_rows);
        if total == 0 {
            lines.push(Line::from(Span::styled(
                fit_width("No conversations match.", content_width),
                THEME.muted(),
            )));
        } else {
            for offset in 0..visible_count {
                let index = self.session_picker_scroll + offset;
                let entry = &self.session_picker_matches[index];
                let selected = index == self.session_picker_selected;
                let style = if selected {
                    THEME.selected()
                } else {
                    Style::default().fg(THEME.text).bg(THEME.surface)
                };
                let detail_style = if selected {
                    THEME.selected()
                } else {
                    Style::default().fg(THEME.text_muted).bg(THEME.surface)
                };
                let marker = if entry.id == self.active_session.as_str() {
                    "●"
                } else {
                    " "
                };
                let state = if entry.live {
                    "live"
                } else {
                    entry.status.as_str()
                };
                let title = if entry.title.trim().is_empty() {
                    entry.id.as_str()
                } else {
                    entry.title.as_str()
                };
                let summary = format!(
                    "{marker} {title}  {} turn{} · {} · {state}",
                    entry.turn_count,
                    if entry.turn_count == 1 { "" } else { "s" },
                    relative_age(entry.updated_at_ts),
                );
                let preview = if entry.preview.trim().is_empty() {
                    format!("  {}", entry.id)
                } else {
                    format!("  {}", entry.preview)
                };
                lines.push(Line::from(Span::styled(
                    fit_width(&summary, content_width),
                    style,
                )));
                lines.push(Line::from(Span::styled(
                    fit_width(&preview, content_width),
                    detail_style,
                )));
            }
        }

        let title = if total > visible_count {
            format!(
                " conversations  {}-{}/{} ",
                self.session_picker_scroll + 1,
                (self.session_picker_scroll + visible_count).min(total),
                total
            )
        } else {
            format!(" conversations  {total} ")
        };
        let widget = Paragraph::new(Text::from(lines))
            .style(Style::default().fg(THEME.text).bg(THEME.surface))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(THEME.border_active))
                    .style(Style::default().bg(THEME.surface))
                    .title(title),
            );
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
    }

    fn draw_slash_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.slash_matches.len();
        if total == 0 {
            self.layout.slash_popup = Rect::default();
            return;
        }

        let Some((popup_x, anchor_y, popup_width, max_height)) =
            popup_space(frame.area(), input_area, 72)
        else {
            self.layout.slash_popup = Rect::default();
            return;
        };
        if max_height < 3 {
            self.layout.slash_popup = Rect::default();
            return;
        }

        // The popup is a virtual list: cap the visible count and scroll a
        // window over the full match set. Keep the selected item inside the
        // visible window.
        let available_rows = usize::from(max_height - 2);
        let visible_count = total.min(SLASH_MAX_VISIBLE).min(available_rows);

        // Adjust slash_scroll so the selected item stays visible. We do this
        // here (during draw) rather than in the selection handlers so the
        // window always follows the selection, including mouse-driven picks.
        if self.slash_selected < self.slash_scroll {
            self.slash_scroll = self.slash_selected;
        } else if self.slash_selected >= self.slash_scroll + visible_count {
            self.slash_scroll = self.slash_selected - visible_count + 1;
        }
        self.slash_scroll = self.slash_scroll.min(total.saturating_sub(visible_count));

        let popup_height = visible_count as u16 + 2; // +2 for top/bottom border
        let popup_y = anchor_y + 1 - popup_height;
        let popup_area = Rect {
            x: popup_x,
            y: popup_y,
            width: popup_width,
            height: popup_height,
        };
        self.layout.slash_popup = popup_area;

        let model_picker = self.current_model_query().is_some();
        let mut lines = Vec::with_capacity(visible_count);
        for offset in 0..visible_count {
            let idx = self.slash_scroll + offset;
            if idx >= total {
                break;
            }
            let entry = &self.slash_matches[idx];
            let style = if idx == self.slash_selected {
                THEME.selected()
            } else {
                Style::default().fg(THEME.text).bg(THEME.surface)
            };
            let label = if model_picker {
                format!(
                    "{}  {:7}  {}",
                    entry.name.strip_prefix("model ").unwrap_or(&entry.name),
                    entry.source,
                    entry.description
                )
            } else {
                format!(
                    "/{:<12} {}  {}",
                    entry.name, entry.source, entry.description
                )
            };
            lines.push(Line::from(Span::styled(
                fit_width(&label, popup_width.saturating_sub(2) as usize),
                style,
            )));
        }

        // Title shows scroll position when there are more items than fit.
        let popup_name = if model_picker { "models" } else { "actions" };
        let title = if total > visible_count {
            format!(
                " {popup_name}  {}-{}/{} ",
                self.slash_scroll + 1,
                (self.slash_scroll + visible_count).min(total),
                total
            )
        } else {
            format!(" {popup_name} ")
        };

        let widget = Paragraph::new(Text::from(lines))
            .style(Style::default().fg(THEME.text).bg(THEME.surface))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(THEME.border_active))
                    .style(Style::default().bg(THEME.surface))
                    .title(title),
            );
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
    }

    fn draw_file_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.file_matches.len();
        if total == 0 {
            self.layout.slash_popup = Rect::default();
            return;
        }

        let Some((popup_x, anchor_y, popup_width, max_height)) =
            popup_space(frame.area(), input_area, 72)
        else {
            self.layout.slash_popup = Rect::default();
            return;
        };
        if max_height < 3 {
            self.layout.slash_popup = Rect::default();
            return;
        }
        let available_rows = usize::from(max_height - 2);
        let visible_count = total.min(FILE_MAX_VISIBLE).min(available_rows);
        if self.file_selected < self.file_scroll {
            self.file_scroll = self.file_selected;
        } else if self.file_selected >= self.file_scroll + visible_count {
            self.file_scroll = self.file_selected - visible_count + 1;
        }
        self.file_scroll = self.file_scroll.min(total.saturating_sub(visible_count));

        let popup_height = visible_count as u16 + 2;
        let popup_y = anchor_y + 1 - popup_height;
        let popup_area = Rect {
            x: popup_x,
            y: popup_y,
            width: popup_width,
            height: popup_height,
        };
        self.layout.slash_popup = popup_area;

        let max_path_width = popup_width.saturating_sub(4) as usize;
        let mut lines = Vec::with_capacity(visible_count);
        for offset in 0..visible_count {
            let idx = self.file_scroll + offset;
            if idx >= total {
                break;
            }
            let path = &self.file_matches[idx];
            let style = if idx == self.file_selected {
                THEME.selected()
            } else {
                Style::default().fg(THEME.text).bg(THEME.surface)
            };
            lines.push(Line::from(Span::styled(
                fit_width(&format!("@{path}"), max_path_width),
                style,
            )));
        }

        let title = if total > visible_count {
            format!(
                " files  {}-{}/{} ",
                self.file_scroll + 1,
                (self.file_scroll + visible_count).min(total),
                total
            )
        } else {
            " files ".to_string()
        };

        let widget = Paragraph::new(Text::from(lines))
            .style(Style::default().fg(THEME.text).bg(THEME.surface))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(THEME.border_active))
                    .style(Style::default().bg(THEME.surface))
                    .title(title),
            );
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
    }
}

fn relative_age(updated_at_ts: u64) -> String {
    if updated_at_ts == 0 {
        return "this run".to_string();
    }
    let now = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let seconds = now.saturating_sub(updated_at_ts) / 1000;
    match seconds {
        0..=59 => "now".to_string(),
        60..=3_599 => format!("{}m ago", seconds / 60),
        3_600..=86_399 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

fn sub_agents_lines(entries: &[SubAgentInfo]) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return vec![Line::from(Span::styled("No sub-agents.", THEME.muted()))];
    }
    let mut lines = Vec::with_capacity(entries.len() * 2);
    for entry in entries {
        let (badge, color) = subagent_badge(entry.status);
        let id_tail = short_id(&entry.id);
        lines.push(Line::from(vec![
            Span::styled(
                format!("{badge} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(truncate(&entry.label, 28)),
            Span::styled(format!("  {id_tail}"), THEME.muted()),
        ]));
        if let Some(text) = entry.last_text.as_deref() {
            let snippet = truncate(text, 32);
            lines.push(Line::from(format!("  {snippet}")));
        }
        if let Some(error) = entry.error.as_deref() {
            lines.push(Line::from(vec![Span::styled(
                format!("  ! {}", truncate(error, 30)),
                Style::default().fg(THEME.error),
            )]));
        }
    }
    lines
}

fn tasks_lines(entries: &[TaskInfo]) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return vec![Line::from(Span::styled(
            "No background tasks.",
            THEME.muted(),
        ))];
    }
    let mut lines = Vec::with_capacity(entries.len() * 2);
    for entry in entries {
        let (badge, color) = task_badge(entry.status);
        let kind = task_kind_label(&entry.kind);
        lines.push(Line::from(vec![
            Span::styled(
                format!("{badge} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{kind} "), Style::default().fg(THEME.path)),
            Span::raw(truncate(&entry.label, 22)),
        ]));
        if let Some(progress) = entry.progress.as_deref() {
            lines.push(Line::from(format!("  {}", truncate(progress, 32))));
        }
        if let Some(error) = entry.error.as_deref() {
            lines.push(Line::from(vec![Span::styled(
                format!("  ! {}", truncate(error, 30)),
                Style::default().fg(THEME.error),
            )]));
        }
    }
    lines
}

fn providers_lines(providers: &[ProviderSummary]) -> Vec<Line<'static>> {
    if providers.is_empty() {
        return vec![Line::from(Span::styled(
            "No providers in registry.",
            THEME.muted(),
        ))];
    }
    let mut lines = Vec::with_capacity(providers.len());
    for entry in providers {
        let (badge, color) = key_source_badge(&entry.key_source);
        let name_style = if entry.enabled {
            Style::default()
        } else {
            THEME.muted().add_modifier(Modifier::CROSSED_OUT)
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("{badge} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{:14}", entry.id.as_route_name()), name_style),
            Span::styled(format!("  {:>3} models", entry.model_count), THEME.muted()),
        ]));
    }
    lines
}

fn key_source_badge(source: &KeySource) -> (&'static str, Color) {
    match source {
        KeySource::None => ("○", THEME.text_muted),
        KeySource::Env(_) => ("env", THEME.info),
        KeySource::Config => ("cfg", THEME.success),
        KeySource::Subscription => ("sub", THEME.success),
    }
}

fn activity_lines(activity: &[String]) -> Vec<Line<'static>> {
    if activity.is_empty() {
        return vec![Line::from(Span::styled(
            "No tool or runtime events yet.",
            THEME.muted(),
        ))];
    }
    activity
        .iter()
        .rev()
        .take(12)
        .rev()
        .map(|item| Line::from(truncate(item, 34)))
        .collect()
}

fn subagent_badge(status: SubAgentStatus) -> (&'static str, Color) {
    match status {
        SubAgentStatus::Spawning => ("◇", THEME.text_muted),
        SubAgentStatus::Running => ("◆", THEME.live),
        SubAgentStatus::Done => ("✓", THEME.success),
        SubAgentStatus::Failed => ("×", THEME.error),
        SubAgentStatus::Aborted => ("−", THEME.warning),
    }
}

fn task_badge(status: TaskStatus) -> (&'static str, Color) {
    match status {
        TaskStatus::Pending => ("◇", THEME.text_muted),
        TaskStatus::Running => ("◆", THEME.live),
        TaskStatus::Completed => ("✓", THEME.success),
        TaskStatus::Failed => ("×", THEME.error),
    }
}

fn task_kind_label(kind: &TaskKind) -> String {
    match kind {
        TaskKind::Shell => "shell".to_string(),
        TaskKind::MemoryDream => "dream".to_string(),
        TaskKind::Mcp => "mcp".to_string(),
        TaskKind::Workflow => "flow".to_string(),
        TaskKind::Other(name) => truncate(name, 8),
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use crate::memory::paths::RuntimePaths;
    use crate::runtime::chat_runtime::Runtime;
    use crate::runtime::conversation::{
        ConversationItemRecord, ConversationTurnRecord, ToolCategory,
    };
    use crate::runtime::run::RunKind;

    #[test]
    fn composer_layout_tracks_multiline_cursor() {
        let layout = composer_layout("abc\ndef", 5, 10);
        assert_eq!(layout.lines, ["abc", "def"]);
        assert_eq!((layout.cursor_row, layout.cursor_col), (1, 1));
    }

    #[test]
    fn composer_layout_wraps_long_and_wide_input() {
        let ascii = composer_layout("abcd", 4, 3);
        assert_eq!(ascii.lines, ["abc", "d"]);
        assert_eq!((ascii.cursor_row, ascii.cursor_col), (1, 1));

        let wide = composer_layout("你好a", 2, 4);
        assert_eq!(wide.lines, ["你好", "a"]);
        assert_eq!((wide.cursor_row, wide.cursor_col), (1, 0));

        let mixed = composer_layout("e\u{301}─你", 4, 8);
        assert_eq!(mixed.lines, ["e\u{301}─你"]);
        assert_eq!((mixed.cursor_row, mixed.cursor_col), (0, 4));
    }

    #[test]
    fn fit_width_never_overflows_or_adds_a_suffix() {
        assert_eq!(fit_width("abc你好", 5), "abc你");
        assert_eq!(display_width(&fit_width("abc你好", 5)), 5);
    }

    #[test]
    fn tool_activity_renders_collapsed_and_expanded() {
        let item = crate::runtime::conversation::ConversationItemRecord {
            source: None,
            item_id: "tool:call-1".to_string(),
            sequence: 1,
            revision: 2,
            status: ConversationStatus::Completed,
            started_at_ts: 1,
            completed_at_ts: Some(2),
            content: ConversationItemContent::ToolCall {
                tool_call_id: "call-1".to_string(),
                tool_name: "read".to_string(),
                category: crate::runtime::conversation::ToolCategory::Explore,
                summary: "Read Cargo.toml".to_string(),
            },
        };
        let block = TimelineBlock {
            key: "group:run:tool".to_string(),
            status: ConversationStatus::Completed,
            kind: TimelineBlockKind::Activity { items: vec![item] },
        };
        let lines = render_timeline_block(&block, 40, true, false)
            .into_iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();

        assert!(lines[0].contains("Explored 1 file"));
        assert!(lines[1].contains("Read Cargo.toml"));

        let collapsed = render_timeline_block(&block, 40, false, false);
        assert_eq!(collapsed.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conversation_buffers_render_markdown_at_supported_sizes() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.conversation = sample_conversation();
        app.focus = FocusPane::Conversation;
        app.follow_latest = false;

        for (width, height) in [(60, 20), (80, 24), (120, 40)] {
            app.conversation_scroll = 0;
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let rendered = buffer_text(terminal.backend().buffer());
            if std::env::var_os("MIUMIU_TUI_DUMP").is_some() {
                eprintln!("\n--- {width}x{height} ---\n{rendered}");
            }
            assert!(rendered.contains("miumiu"));
            assert!(rendered.contains("ready"));
            assert!(rendered.contains("prompt"));
            assert!(rendered.contains('❯'));
            assert!(rendered.contains('╭'));
            assert!(rendered.contains('你'));
            assert!(rendered.contains('好'));
            assert!(rendered.contains("Explored 1 file"));
            assert!(!rendered.contains("**bold**"));
            assert!(app.conversation_scroll <= app.conversation_max_scroll);
            let dock = app.action_dock(width as usize - 2);
            assert!(display_width(&dock) <= width as usize - 2);
            if width == 60 {
                assert!(dock.contains("Tab input"));
            }
        }

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn selection_disclosure_and_mouse_headers_share_layout() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.conversation = sample_conversation();
        app.focus = FocusPane::Conversation;
        app.follow_latest = false;
        let activity = build_timeline(&app.conversation)
            .into_iter()
            .find(|block| matches!(block.kind, TimelineBlockKind::Activity { .. }))
            .unwrap();
        app.selected_block = Some(activity.key.clone());

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let collapsed_layout = app
            .conversation_block_layouts
            .iter()
            .find(|layout| layout.key == activity.key)
            .cloned()
            .unwrap();
        let hit = app
            .conversation_hits
            .iter()
            .find(|hit| hit.key == activity.key)
            .cloned()
            .unwrap();
        let transcript = app.layout.conversation;
        assert!((transcript.x + TRANSCRIPT_HORIZONTAL_PADDING
            ..transcript.right() - TRANSCRIPT_HORIZONTAL_PADDING)
            .any(|x| {
                terminal
                    .backend()
                    .buffer()
                    .cell((x, hit.row))
                    .is_some_and(|cell| cell.bg == THEME.surface_active)
            }));

        app.expansion_overrides.insert(activity.key.clone(), true);
        app.selection_needs_reveal = true;
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let expanded_layout = app
            .conversation_block_layouts
            .iter()
            .find(|layout| layout.key == activity.key)
            .unwrap();
        assert_eq!(collapsed_layout.start_line, expanded_layout.start_line);
        assert!(expanded_layout.line_count > collapsed_layout.line_count);
        assert_eq!(
            app.conversation_hits
                .iter()
                .find(|candidate| candidate.key == activity.key)
                .map(|candidate| candidate.row),
            Some(hit.row)
        );

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn work_summary_counts_only_nonterminal_work() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.tasks = vec![
            TaskInfo {
                id: "pending".to_string(),
                kind: TaskKind::Shell,
                label: "pending".to_string(),
                status: TaskStatus::Pending,
                started_at_ts: 1,
                finished_at_ts: None,
                progress: None,
                error: None,
            },
            TaskInfo {
                id: "done".to_string(),
                kind: TaskKind::Shell,
                label: "done".to_string(),
                status: TaskStatus::Completed,
                started_at_ts: 1,
                finished_at_ts: Some(2),
                progress: None,
                error: None,
            },
        ];
        app.sub_agents = vec![
            SubAgentInfo {
                id: "running".to_string(),
                parent_id: None,
                label: "running".to_string(),
                status: SubAgentStatus::Running,
                started_at_ts: 1,
                finished_at_ts: None,
                last_text: None,
                error: None,
            },
            SubAgentInfo {
                id: "done".to_string(),
                parent_id: None,
                label: "done".to_string(),
                status: SubAgentStatus::Done,
                started_at_ts: 1,
                finished_at_ts: Some(2),
                last_text: None,
                error: None,
            },
        ];

        assert_eq!(app.work_summary().as_deref(), Some("1 task · 1 agent"));

        app.conversation.clear();
        app.pending = true;
        app.panel_visible = true;
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        if std::env::var_os("MIUMIU_TUI_DUMP").is_some() {
            eprintln!("\n--- live work + runtime ---\n{rendered}");
        }
        assert!(rendered.contains("working"));
        assert!(rendered.contains("1 task"));
        assert!(rendered.contains("1 agent"));
        assert!(rendered.contains("runtime"));
        assert!(rendered.contains("Esc abort"));

        app.input = "/he".to_string();
        app.cursor = app.input.chars().count();
        app.refresh_slash_matches();
        assert!(app.slash_popup_visible());
        assert!(app.action_dock(60).contains("Esc close"));

        app.tasks[0].status = TaskStatus::Completed;
        app.sub_agents[0].status = SubAgentStatus::Done;
        assert_eq!(app.work_summary(), None);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completion_popups_stay_inside_short_terminals() {
        let (_tmp, runtime, mut app) = test_app().await;
        app.input = "/".to_string();
        app.cursor = 1;
        app.refresh_slash_matches();
        assert!(app.slash_matches.len() > 6);

        let backend = TestBackend::new(80, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.layout.slash_popup.height >= 3);
        assert!(app.layout.slash_popup.bottom() <= 10);

        for height in [1, 2] {
            let backend = TestBackend::new(80, height);
            let mut tiny = Terminal::new(backend).unwrap();
            tiny.draw(|frame| app.draw(frame)).unwrap();
            assert_eq!(app.layout.slash_popup, Rect::default());
        }

        app.input = "@".to_string();
        app.cursor = 1;
        app.slash_matches.clear();
        app.file_matches = (0..20)
            .map(|index| format!("src/file-{index}.rs"))
            .collect();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(app.file_popup_visible());
        assert!(app.layout.slash_popup.height >= 3);
        assert!(app.layout.slash_popup.bottom() <= 10);

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[test]
    fn large_command_preview_retains_edges_and_omission_count() {
        let output = (0..80)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let block = TimelineBlock {
            key: "command".to_string(),
            status: ConversationStatus::Completed,
            kind: TimelineBlockKind::Command {
                command: "generate-output".to_string(),
                output,
                exit_code: Some(0),
            },
        };
        let text = render_timeline_block(&block, 120, true, true)
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("line 0"));
        assert!(text.contains("30 lines omitted"));
        assert!(text.contains("line 79"));
    }

    fn sample_conversation() -> Vec<ConversationTurnRecord> {
        let mut turn =
            ConversationTurnRecord::new("session", "run", RunKind::Chat, "你好，查看 **bold**");
        turn.status = ConversationStatus::Completed;
        turn.items.extend([
            test_item(
                "reason",
                1,
                ConversationItemContent::Reasoning {
                    text: "Inspecting the workspace".to_string(),
                },
            ),
            test_item(
                "tool",
                2,
                ConversationItemContent::ToolCall {
                    tool_call_id: "call-1".to_string(),
                    tool_name: "read".to_string(),
                    category: ToolCategory::Explore,
                    summary: "Read `Cargo.toml`".to_string(),
                },
            ),
            test_item(
                "assistant",
                3,
                ConversationItemContent::AssistantMessage {
                    text: "**bold** result\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn main() {}\n```"
                        .to_string(),
                },
            ),
        ]);
        vec![turn]
    }

    fn test_item(
        id: &str,
        sequence: u64,
        content: ConversationItemContent,
    ) -> ConversationItemRecord {
        ConversationItemRecord {
            source: None,
            item_id: id.to_string(),
            sequence,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 1,
            completed_at_ts: Some(2),
            content,
        }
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
                            "baseUrl": "http://127.0.0.1:1",
                            "models": {
                                "vendor/model": {
                                    "name": "Model",
                                    "limit": { "context": 4096, "output": 512 },
                                    "capabilities": {
                                        "tools": true,
                                        "reasoning": true,
                                        "attachment": false,
                                        "modalities": { "input": ["text"], "output": ["text"] }
                                    }
                                }
                            }
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "vendor/model" },
                        "memory_dream": { "provider": "openrouter", "model": "vendor/model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "vendor/model" },
                        "general": { "provider": "openrouter", "model": "vendor/model" }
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

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let mut text = String::new();
        for y in buffer.area.y..buffer.area.bottom() {
            for x in buffer.area.x..buffer.area.right() {
                text.push_str(buffer.cell((x, y)).unwrap().symbol());
            }
            text.push('\n');
        }
        text
    }
}
