use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::llm::registry::KeySource;
use crate::runtime::task_broker::{TaskInfo, TaskKind, TaskStatus};

use super::state::{
    ChatTuiApp, FocusPane, ProviderSummary, FILE_MAX_VISIBLE, MAX_COMPOSER_INPUT_ROWS,
    RIGHT_PANEL_WIDTH, SESSION_MAX_VISIBLE, SLASH_MAX_VISIBLE,
};
use super::support::{display_width, truncate, wrap_text};

const INPUT_PROMPT: &str = "> ";
const MIN_SPLIT_DETAILS_WIDTH: u16 = RIGHT_PANEL_WIDTH + 32;

struct ComposerLayout {
    lines: Vec<String>,
    cursor_row: usize,
    cursor_col: usize,
}

impl ChatTuiApp {
    pub(super) fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let composer_width = frame.area().width.saturating_sub(4).max(1) as usize;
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
            composer.lines.len().clamp(1, MAX_COMPOSER_INPUT_ROWS) as u16 + 3;
        let composer_height = desired_composer_height
            .max(4)
            .min(frame.area().height.saturating_sub(4).max(3));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // status bar
                Constraint::Min(3),    // conversation (+ optional right panel)
                Constraint::Length(composer_height),
            ])
            .split(frame.area());

        // Middle row: conversation fills the full width when the right panel
        // is collapsed; otherwise it shares the space with the panel.
        let narrow_details = self.panel_visible && frame.area().width < MIN_SPLIT_DETAILS_WIDTH;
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
    }

    /// Single-line status bar with a compact fallback for narrow terminals.
    fn draw_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let skill = self.active_skill.as_deref().unwrap_or("none");
        let agent = self.active_agent.as_deref().unwrap_or("main");
        let model = self
            .active_chat_model()
            .unwrap_or_else(|| "none".to_string());
        let status = if self.pending { "streaming" } else { "idle" };

        let full_context = format!(
            "miumiu  session {}  {}  model {}  agent {}  skill {}",
            short_id(self.active_session.session_id()),
            status,
            model,
            agent,
            skill,
        );
        let model_context = format!(
            "miumiu  {}  {}  {}",
            short_id(self.active_session.session_id()),
            status,
            model
        );
        let compact_context = format!(
            "miumiu  {}  {}",
            short_id(self.active_session.session_id()),
            status
        );
        let shortcuts = if self.pending {
            "Esc abort  ^P commands  ^B details  ^C quit"
        } else {
            "^P commands  ^B details  ^C quit"
        };
        let width = area.width as usize;
        let context = [full_context, model_context, compact_context]
            .into_iter()
            .find(|context| display_width(context) + display_width(shortcuts) + 2 <= width)
            .unwrap_or_else(|| format!("miumiu  {status}"));

        let show_shortcuts = display_width(&context) + display_width(shortcuts) + 2 <= width;
        let context_width = if show_shortcuts {
            width.saturating_sub(display_width(shortcuts) + 2)
        } else {
            width
        };
        let context = fit_width(&context, context_width);
        let context_display_width = display_width(&context);
        let mut spans = vec![Span::styled(
            context,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )];
        if show_shortcuts {
            let padding = width.saturating_sub(context_display_width + display_width(shortcuts));
            spans.push(Span::raw(" ".repeat(padding)));
            spans.push(Span::styled(
                shortcuts,
                Style::default().fg(Color::DarkGray),
            ));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// Conversation rendered as a virtual list: only the entries in the
    /// visible window are wrapped and turned into `Line` objects. Entirely
    /// off-screen entries are counted (for scroll bounds) but never built,
    /// so a transcript of any size stays cheap to render.
    fn draw_conversation(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let content_width = (area.width.saturating_sub(2)) as usize; // left + right border
        let content_height = (area.height.saturating_sub(2)) as usize; // top + bottom border
        let body_width = content_width.saturating_sub(2); // "  " indent

        // Count total lines to compute the scroll bound. This iterates all
        // entries but only counts lines (no allocation) — cheap even for
        // long transcripts.
        let total_lines: usize = self
            .transcript
            .iter()
            .map(|entry| entry_line_count(entry, body_width, self.thinking_visible))
            .sum();

        let max_scroll = total_lines.saturating_sub(content_height);
        self.conversation_max_scroll = max_scroll;

        // When follow_latest is set (the default, and after new output arrives)
        // we pin the view to the bottom. Otherwise honour the user's scroll
        // position, clamped to the valid range.
        let scroll = if self.follow_latest {
            max_scroll
        } else {
            self.conversation_scroll.min(max_scroll)
        };
        self.conversation_scroll = scroll;

        // Build only the lines in the visible window.
        let visible = self.transcript_lines(content_width, scroll, content_height);

        let title = if self.focus == FocusPane::Conversation {
            "Conversation *"
        } else {
            "Conversation"
        };
        let widget = Paragraph::new(Text::from(visible))
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(widget, area);
    }

    fn draw_right_panel(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let sections = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Percentage(25),
                Constraint::Percentage(25),
                Constraint::Percentage(25),
                Constraint::Min(4),
            ])
            .split(area);

        let focused = self.focus == FocusPane::RightPanel;
        let scroll = self.right_panel_scroll;

        self.draw_panel_section(
            frame,
            sections[0],
            "Sub-agents",
            focused,
            sub_agents_lines(&self.sub_agents),
            scroll,
        );
        self.draw_panel_section(
            frame,
            sections[1],
            "Background Tasks",
            focused,
            tasks_lines(&self.tasks),
            scroll,
        );
        self.draw_panel_section(
            frame,
            sections[2],
            "Providers",
            focused,
            providers_lines(&self.providers),
            scroll,
        );
        self.draw_panel_section(
            frame,
            sections[3],
            "Activity",
            focused,
            activity_lines(&self.activity),
            scroll,
        );
    }

    fn draw_compact_details(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let mut lines = Vec::new();
        for (title, section) in [
            ("Sub-agents", sub_agents_lines(&self.sub_agents)),
            ("Background Tasks", tasks_lines(&self.tasks)),
            ("Providers", providers_lines(&self.providers)),
            ("Activity", activity_lines(&self.activity)),
        ] {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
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
        let title = if self.focus == FocusPane::RightPanel {
            "Runtime Details *"
        } else {
            "Runtime Details"
        };
        let widget = Paragraph::new(Text::from(visible))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    fn draw_panel_section(
        &self,
        frame: &mut ratatui::Frame<'_>,
        area: Rect,
        title: &str,
        focused: bool,
        lines: Vec<Line<'static>>,
        scroll: usize,
    ) {
        let title = if focused {
            format!("{title} *")
        } else {
            title.to_string()
        };
        let content_height = (area.height.saturating_sub(2)) as usize;
        let max_scroll = lines.len().saturating_sub(content_height);
        let scroll = scroll.min(max_scroll);
        let visible: Vec<Line<'static>> = lines
            .into_iter()
            .skip(scroll)
            .take(content_height)
            .collect();
        let widget = Paragraph::new(Text::from(visible))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    /// Input composer: prompt glyph + text on the first line, a contextual
    /// hint on the second, and the hardware cursor positioned under the
    /// actual insertion point so the user sees where they type.
    fn draw_input(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = if self.session_picker_open {
            "Find conversation *"
        } else if self.focus == FocusPane::Input {
            "Composer *"
        } else {
            "Composer"
        };

        let hint = if self.session_picker_open {
            "Conversations | Type to filter | Up/Down select | Enter open | Esc close"
        } else if self.pending {
            "Assistant is responding... Esc aborts"
        } else if self.model_popup_visible() {
            "Models | Type to filter | Up/Down select | Enter switch | Esc close"
        } else if self.file_popup_visible() {
            "Files | Up/Down select | Tab complete | Enter choose"
        } else if self.input.trim_start().starts_with('/') {
            "Commands | Up/Down select | Tab complete | Enter run"
        } else if self.input.trim_start().starts_with('!') {
            "Shell | Enter runs in the workspace"
        } else if self.input.contains('@') {
            "References | @agent routes | @path attaches a file"
        } else {
            "Shift+Enter newline | Up/Down history | ^P commands"
        };

        let body_width = area.width.saturating_sub(4).max(1) as usize;
        let (composer_text, composer_cursor) = if self.session_picker_open {
            (
                self.session_picker_query.as_str(),
                self.session_picker_query.chars().count(),
            )
        } else {
            (self.input.as_str(), self.cursor)
        };
        let composer = composer_layout(composer_text, composer_cursor, body_width);
        let content_height = area.height.saturating_sub(2) as usize;
        let input_height = content_height.saturating_sub(1).max(1);
        let start = composer
            .cursor_row
            .saturating_sub(input_height.saturating_sub(1))
            .min(composer.lines.len().saturating_sub(input_height));
        let mut lines = composer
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
        lines.push(Line::from(Span::styled(
            fit_width(hint, area.width.saturating_sub(2) as usize),
            Style::default().fg(Color::DarkGray),
        )));

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);

        let prompt_width = display_width(INPUT_PROMPT);
        let cursor_col = 1 + prompt_width + composer.cursor_col;
        let max_col = (area.x + area.width).saturating_sub(2);
        let cursor_x = (area.x + cursor_col as u16).min(max_col);
        let cursor_y = area.y + 1 + composer.cursor_row.saturating_sub(start) as u16;

        if self.focus == FocusPane::Input {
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

    /// Build only the lines in the visible window `[scroll, scroll +
    /// content_height)`. Entries entirely above the window are counted for
    /// the offset but never wrapped or allocated; entries entirely below are
    /// skipped. This is the virtual-list property: work is proportional to
    /// the visible window, not the transcript length.
    fn transcript_lines(
        &self,
        max_width: usize,
        scroll: usize,
        content_height: usize,
    ) -> Vec<Line<'static>> {
        let body_width = max_width.saturating_sub(2);
        let visible_end = scroll + content_height;

        let mut lines = Vec::new();
        let mut line_offset = 0;

        for entry in &self.transcript {
            let count = entry_line_count(entry, body_width, self.thinking_visible);

            // Skip entries entirely above the visible window.
            if line_offset + count <= scroll {
                line_offset += count;
                continue;
            }

            // Stop once we've passed the visible window.
            if line_offset >= visible_end {
                break;
            }

            // Build this entry's lines and keep only those in the window.
            for (i, line) in build_entry_lines(entry, body_width, self.thinking_visible)
                .into_iter()
                .enumerate()
            {
                let global = line_offset + i;
                if global >= scroll && global < visible_end {
                    lines.push(line);
                }
            }
            line_offset += count;
        }

        if lines.is_empty() {
            lines.push(Line::from(Span::styled(
                "No messages yet. Type a message or /help for commands.",
                Style::default().fg(Color::DarkGray),
            )));
        }

        lines
    }
}

/// Count how many visual lines an entry produces at the given body wrap
/// width. Used for scroll-bound computation without allocating `Line`s.
fn entry_line_count(
    entry: &super::state::TranscriptEntry,
    body_width: usize,
    thinking_visible: bool,
) -> usize {
    // 1 header line + wrapped body lines + 1 trailing empty line. An empty
    // body adds an extra "  " placeholder line.
    let body_lines: usize = entry
        .body
        .lines()
        .map(|line| wrap_text(line, body_width).len())
        .sum();
    let reasoning_lines = if thinking_visible && !entry.reasoning.trim().is_empty() {
        1 + entry
            .reasoning
            .lines()
            .map(|line| wrap_text(line, body_width).len())
            .sum::<usize>()
    } else {
        0
    };
    1 + reasoning_lines + body_lines + if entry.body.is_empty() { 1 } else { 0 } + 1
}

/// Build the `Line`s for a single transcript entry. The header carries the
/// role colour and a streaming indicator; body lines are word-wrapped to
/// `body_width` and indented by two spaces.
fn build_entry_lines(
    entry: &super::state::TranscriptEntry,
    body_width: usize,
    thinking_visible: bool,
) -> Vec<Line<'static>> {
    let accent = match entry.role {
        super::state::EntryRole::User => Color::Green,
        super::state::EntryRole::Assistant => Color::Yellow,
        super::state::EntryRole::Tool => Color::Magenta,
        super::state::EntryRole::System => Color::Blue,
    };

    let mut lines = Vec::new();

    let mut header = format!("{}:", entry.title);
    if entry.streaming {
        header.push('▌');
    }
    lines.push(Line::from(vec![Span::styled(
        header,
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )]));

    if thinking_visible && !entry.reasoning.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            "  thinking",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
        for reasoning_line in entry.reasoning.lines() {
            for wrapped in wrap_text(reasoning_line, body_width) {
                lines.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }

    for body_line in entry.body.lines() {
        for wrapped in wrap_text(body_line, body_width) {
            lines.push(Line::from(format!("  {wrapped}")));
        }
    }
    if entry.body.is_empty() {
        lines.push(Line::from("  "));
    }
    lines.push(Line::from(""));

    lines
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

impl ChatTuiApp {
    fn draw_session_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.session_picker_matches.len();
        let available = usize::from(input_area.y.saturating_sub(1) / 2).max(1);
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
        let popup_y = input_area.y.saturating_sub(popup_height.saturating_sub(1));
        let popup_area = Rect {
            x: input_area.x,
            y: popup_y,
            width: input_area.width,
            height: popup_height,
        };
        self.layout.session_popup = popup_area;

        let content_width = popup_area.width.saturating_sub(2) as usize;
        let mut lines = Vec::with_capacity(content_rows);
        if total == 0 {
            lines.push(Line::from(Span::styled(
                fit_width("No conversations match.", content_width),
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            for offset in 0..visible_count {
                let index = self.session_picker_scroll + offset;
                let entry = &self.session_picker_matches[index];
                let selected = index == self.session_picker_selected;
                let style = if selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let detail_style = if selected {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let marker = if entry.id == self.active_session.session_id() {
                    ">"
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
                    "{marker} {title}  {} turn{} | {} | {state}",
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
                "Conversations  {}-{}/{}",
                self.session_picker_scroll + 1,
                (self.session_picker_scroll + visible_count).min(total),
                total
            )
        } else {
            format!("Conversations  {total}")
        };
        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
    }

    fn draw_slash_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.slash_matches.len();
        if total == 0 {
            self.layout.slash_popup = Rect::default();
            return;
        }

        // The popup is a virtual list: cap the visible count and scroll a
        // window over the full match set. Keep the selected item inside the
        // visible window.
        let visible_count = total.min(SLASH_MAX_VISIBLE);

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
        let popup_width = input_area.width.min(72);
        let popup_y = input_area.y.saturating_sub(popup_height.saturating_sub(1));
        let popup_area = Rect {
            x: input_area.x,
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
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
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
        let popup_name = if model_picker { "Models" } else { "Commands" };
        let title = if total > visible_count {
            format!(
                "{popup_name}  {}-{}/{}",
                self.slash_scroll + 1,
                (self.slash_scroll + visible_count).min(total),
                total
            )
        } else {
            popup_name.to_string()
        };

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title));
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
    }

    fn draw_file_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let total = self.file_matches.len();
        if total == 0 {
            self.layout.slash_popup = Rect::default();
            return;
        }

        let visible_count = total.min(FILE_MAX_VISIBLE);
        if self.file_selected < self.file_scroll {
            self.file_scroll = self.file_selected;
        } else if self.file_selected >= self.file_scroll + visible_count {
            self.file_scroll = self.file_selected - visible_count + 1;
        }
        self.file_scroll = self.file_scroll.min(total.saturating_sub(visible_count));

        let popup_height = visible_count as u16 + 2;
        let popup_width = input_area.width.min(72);
        let popup_y = input_area.y.saturating_sub(popup_height.saturating_sub(1));
        let popup_area = Rect {
            x: input_area.x,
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
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(
                fit_width(&format!("@{path}"), max_path_width),
                style,
            )));
        }

        let title = if total > visible_count {
            format!(
                "Files  {}-{}/{}",
                self.file_scroll + 1,
                (self.file_scroll + visible_count).min(total),
                total
            )
        } else {
            "Files".to_string()
        };

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title));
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
        return vec![Line::from(Span::styled(
            "No sub-agents.",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let mut lines = Vec::with_capacity(entries.len() * 2);
    for entry in entries {
        let (badge, color) = subagent_badge(entry.status);
        let id_tail = short_id(&entry.id);
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{badge}] "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(truncate(&entry.label, 28)),
            Span::styled(format!("  {id_tail}"), Style::default().fg(Color::DarkGray)),
        ]));
        if let Some(text) = entry.last_text.as_deref() {
            let snippet = truncate(text, 32);
            lines.push(Line::from(format!("  {snippet}")));
        }
        if let Some(error) = entry.error.as_deref() {
            lines.push(Line::from(vec![Span::styled(
                format!("  ! {}", truncate(error, 30)),
                Style::default().fg(Color::Red),
            )]));
        }
    }
    lines
}

fn tasks_lines(entries: &[TaskInfo]) -> Vec<Line<'static>> {
    if entries.is_empty() {
        return vec![Line::from(Span::styled(
            "No background tasks.",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let mut lines = Vec::with_capacity(entries.len() * 2);
    for entry in entries {
        let (badge, color) = task_badge(entry.status);
        let kind = task_kind_label(&entry.kind);
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{badge}] "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{kind} "), Style::default().fg(Color::Magenta)),
            Span::raw(truncate(&entry.label, 22)),
        ]));
        if let Some(progress) = entry.progress.as_deref() {
            lines.push(Line::from(format!("  {}", truncate(progress, 32))));
        }
        if let Some(error) = entry.error.as_deref() {
            lines.push(Line::from(vec![Span::styled(
                format!("  ! {}", truncate(error, 30)),
                Style::default().fg(Color::Red),
            )]));
        }
    }
    lines
}

fn providers_lines(providers: &[ProviderSummary]) -> Vec<Line<'static>> {
    if providers.is_empty() {
        return vec![Line::from(Span::styled(
            "No providers in registry.",
            Style::default().fg(Color::DarkGray),
        ))];
    }
    let mut lines = Vec::with_capacity(providers.len());
    for entry in providers {
        let (badge, color) = key_source_badge(&entry.key_source);
        let name_style = if entry.enabled {
            Style::default()
        } else {
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::CROSSED_OUT)
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{badge}] "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{:14}", entry.id.as_route_name()), name_style),
            Span::styled(
                format!("  {:>3} models", entry.model_count),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    lines
}

fn key_source_badge(source: &KeySource) -> (&'static str, Color) {
    match source {
        KeySource::None => ("---", Color::DarkGray),
        KeySource::Env(_) => ("env", Color::Cyan),
        KeySource::Config => ("cfg", Color::Green),
        KeySource::Subscription => ("sub", Color::Green),
    }
}

fn activity_lines(activity: &[String]) -> Vec<Line<'static>> {
    if activity.is_empty() {
        return vec![Line::from(Span::styled(
            "No tool or runtime events yet.",
            Style::default().fg(Color::DarkGray),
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
        SubAgentStatus::Spawning => ("..", Color::DarkGray),
        SubAgentStatus::Running => ("rn", Color::Cyan),
        SubAgentStatus::Done => ("ok", Color::Green),
        SubAgentStatus::Failed => ("xx", Color::Red),
        SubAgentStatus::Aborted => ("ab", Color::Yellow),
    }
}

fn task_badge(status: TaskStatus) -> (&'static str, Color) {
    match status {
        TaskStatus::Pending => ("..", Color::DarkGray),
        TaskStatus::Running => ("rn", Color::Cyan),
        TaskStatus::Completed => ("ok", Color::Green),
        TaskStatus::Failed => ("xx", Color::Red),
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
    }

    #[test]
    fn fit_width_never_overflows_or_adds_a_suffix() {
        assert_eq!(fit_width("abc你好", 5), "abc你");
        assert_eq!(display_width(&fit_width("abc你好", 5)), 5);
    }

    #[test]
    fn tool_entry_renders_inline_with_status() {
        let entry = super::super::state::TranscriptEntry {
            role: super::super::state::EntryRole::Tool,
            title: "Tool read".to_string(),
            body: "completed: Cargo.toml".to_string(),
            reasoning: String::new(),
            tool_call_id: Some("call-1".to_string()),
            streaming: false,
        };
        let lines = build_entry_lines(&entry, 40, false)
            .into_iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();

        assert_eq!(lines[0], "Tool read:");
        assert_eq!(lines[1], "  completed: Cargo.toml");
    }
}
