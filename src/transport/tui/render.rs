use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::llm::registry::KeySource;
use crate::runtime::task_broker::{TaskInfo, TaskKind, TaskStatus};

use super::state::{
    ChatTuiApp, FocusPane, ProviderSummary, FILE_MAX_VISIBLE, RIGHT_PANEL_WIDTH, SLASH_MAX_VISIBLE,
};
use super::support::{display_width, truncate, wrap_text};

const INPUT_PROMPT: &str = "> ";

impl ChatTuiApp {
    pub(super) fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // status bar
                Constraint::Min(3),    // conversation (+ optional right panel)
                Constraint::Length(3), // input composer
            ])
            .split(frame.area());

        // Middle row: conversation fills the full width when the right panel
        // is collapsed; otherwise it shares the space with the panel.
        let middle = if self.panel_visible {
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

        self.layout.conversation = middle[0];
        self.layout.right_panel = if self.panel_visible {
            middle[1]
        } else {
            Rect::default()
        };
        self.layout.input = chunks[2];

        self.draw_status(frame, chunks[0]);
        self.draw_conversation(frame, middle[0]);
        if self.panel_visible {
            self.draw_right_panel(frame, middle[1]);
        }
        self.draw_input(frame, chunks[2]);
    }

    /// Single-line status bar: compact context on the left, keyboard hints on
    /// the right. No border so it reads like a true title bar.
    fn draw_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let skill = self.active_skill.as_deref().unwrap_or("none");
        let agent = self.active_agent.as_deref().unwrap_or("main");
        let model = self
            .active_chat_model()
            .unwrap_or_else(|| "none".to_string());
        let status = if self.pending { "streaming" } else { "idle" };

        let left = Line::from(vec![
            Span::styled(
                "miumiu",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  session {}  {}  model {}  agent {}  skill {}",
                short_id(self.active_session.session_id()),
                status,
                model,
                agent,
                skill,
            )),
        ]);

        let right = Line::from(Span::styled(
            "Tab: focus  Ctrl+P: panel  Ctrl+C: quit",
            Style::default().fg(Color::DarkGray),
        ));

        // Render left and right separately so the hints hug the right edge.
        frame.render_widget(Paragraph::new(left).style(Style::default()), area);
        frame.render_widget(
            Paragraph::new(right).alignment(ratatui::layout::Alignment::Right),
            area,
        );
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
            .map(|e| entry_line_count(e, body_width))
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
        let title = if self.focus == FocusPane::Input {
            "Composer *"
        } else {
            "Composer"
        };

        let hint = if self.pending {
            "Assistant is responding…"
        } else if self.input.trim_start().starts_with('/') {
            "Slash command mode  —  Enter to complete or send"
        } else if self.input.trim_start().starts_with('!') {
            "Shell mode  —  Enter to run in the workspace"
        } else if self.input.contains('@') {
            "Mention mode  —  @agent routes, @path attaches a file"
        } else {
            "Type a message, /help for commands, !cmd for shell"
        };

        let lines = vec![
            Line::from(format!("{INPUT_PROMPT}{}", self.input)),
            Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))),
        ];

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);

        // Position the hardware cursor. The cursor lives on the first inner
        // row (area.y + 1); its column is the left border (1) + the prompt's
        // display width + the display width of the input up to the cursor.
        let prompt_width = display_width(INPUT_PROMPT);
        let input_up_to_cursor: String = self.input.chars().take(self.cursor).collect();
        let cursor_col = 1 + prompt_width + display_width(&input_up_to_cursor);

        // Clamp to the inner area so a long line never pushes the cursor off-screen.
        let max_col = (area.x + area.width).saturating_sub(2);
        let cursor_x = (area.x + cursor_col as u16).min(max_col);
        let cursor_y = area.y + 1;

        if self.focus == FocusPane::Input {
            frame.set_cursor_position((cursor_x, cursor_y));
        }

        // Slash completion popup (drawn last so it floats above the input).
        self.layout.slash_popup = Rect::default();
        if self.slash_popup_visible() {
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
            let count = entry_line_count(entry, body_width);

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
            for (i, line) in build_entry_lines(entry, body_width).into_iter().enumerate() {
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
fn entry_line_count(entry: &super::state::TranscriptEntry, body_width: usize) -> usize {
    // 1 header line + wrapped body lines + 1 trailing empty line. An empty
    // body adds an extra "  " placeholder line.
    let body_lines: usize = entry
        .body
        .lines()
        .map(|line| wrap_text(line, body_width).len())
        .sum();
    1 + body_lines + if entry.body.is_empty() { 1 } else { 0 } + 1
}

/// Build the `Line`s for a single transcript entry. The header carries the
/// role colour and a streaming indicator; body lines are word-wrapped to
/// `body_width` and indented by two spaces.
fn build_entry_lines(
    entry: &super::state::TranscriptEntry,
    body_width: usize,
) -> Vec<Line<'static>> {
    let accent = match entry.role {
        super::state::EntryRole::User => Color::Green,
        super::state::EntryRole::Assistant => Color::Yellow,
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

impl ChatTuiApp {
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
        let popup_width = input_area.width.min(60);
        let popup_y = input_area.y.saturating_sub(popup_height.saturating_sub(1));
        let popup_area = Rect {
            x: input_area.x,
            y: popup_y,
            width: popup_width,
            height: popup_height,
        };
        self.layout.slash_popup = popup_area;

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
            lines.push(Line::from(vec![
                Span::styled(format!("/{}", entry.name), style),
                Span::styled(format!("  {}  {}", entry.source, entry.description), style),
            ]));
        }

        // Title shows scroll position when there are more items than fit.
        let title = if total > visible_count {
            format!(
                "Slash  {}-{}/{}",
                self.slash_scroll + 1,
                (self.slash_scroll + visible_count).min(total),
                total
            )
        } else {
            "Slash".to_string()
        };

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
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
                format!("@{}", truncate(path, max_path_width)),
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
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(Clear, popup_area);
        frame.render_widget(widget, popup_area);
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
