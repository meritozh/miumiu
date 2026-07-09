use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::agent::subagent::{SubAgentInfo, SubAgentStatus};
use crate::llm::registry::KeySource;
use crate::runtime::task_broker::{TaskInfo, TaskKind, TaskStatus};

use super::state::{ChatTuiApp, FocusPane, ProviderSummary, RIGHT_PANEL_WIDTH};
use super::support::truncate;

impl ChatTuiApp {
    pub(super) fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let outer = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(4),
            ])
            .split(frame.area());

        let middle = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(40), Constraint::Length(RIGHT_PANEL_WIDTH)])
            .split(outer[1]);

        self.layout.conversation = middle[0];
        self.layout.right_panel = middle[1];
        self.layout.input = outer[2];

        self.draw_status(frame, outer[0]);
        self.draw_conversation(frame, middle[0]);
        self.draw_right_panel(frame, middle[1]);
        self.draw_input(frame, outer[2]);
    }

    fn draw_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let skill = self.active_skill.as_deref().unwrap_or("none");
        let agent = self.active_agent.as_deref().unwrap_or("main");
        let model = self.active_chat_model().unwrap_or_else(|| "none".to_string());
        let status = if self.pending { "streaming" } else { "idle" };
        let focus = match self.focus {
            FocusPane::Conversation => "conversation",
            FocusPane::Input => "input",
            FocusPane::RightPanel => "right",
        };
        let line = Line::from(vec![
            Span::styled(
                "miumiu",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  session {}  status {}  model {}  agent {}  skill {}  focus {}",
                self.active_session.session_id(),
                status,
                model,
                agent,
                skill,
                focus
            )),
        ]);
        let help = Line::from("Enter send  Tab focus  Wheel scroll  /<cmd> commands  Ctrl+C quit");
        let widget = Paragraph::new(Text::from(vec![line, help]))
            .block(Block::default().borders(Borders::ALL).title("Status"));
        frame.render_widget(widget, area);
    }

    fn draw_conversation(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = if self.focus == FocusPane::Conversation {
            "Conversation *"
        } else {
            "Conversation"
        };
        let lines = self.transcript_lines();
        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false })
            .scroll((self.conversation_scroll, 0));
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
        scroll: u16,
    ) {
        let title = if focused {
            format!("{title} *")
        } else {
            title.to_string()
        };
        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0));
        frame.render_widget(widget, area);
    }

    fn draw_input(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = if self.focus == FocusPane::Input {
            "Composer *"
        } else {
            "Composer"
        };
        let mut lines = vec![
            Line::from(self.input.as_str()),
            Line::from(""),
            Line::from("/help  /clear  /new  /agents  /agent <name>  /skills  /tools"),
        ];
        if self.pending {
            lines[1] = Line::from("Assistant is responding...");
        } else if self.input.trim_start().starts_with('/') {
            lines[1] = Line::from("Slash command mode");
        } else if self.input.contains('@') {
            lines[1] = Line::from("Mention mode");
        }

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);

        self.layout.slash_popup = Rect::default();
        if self.slash_popup_visible() {
            self.draw_slash_popup(frame, area);
        }
    }

    fn transcript_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for entry in &self.transcript {
            let accent = match entry.role {
                super::state::EntryRole::User => Color::Green,
                super::state::EntryRole::Assistant => Color::Yellow,
                super::state::EntryRole::System => Color::Blue,
            };
            let mut header = format!("{}:", entry.title);
            if entry.streaming {
                header.push_str(" streaming");
            }
            lines.push(Line::from(vec![Span::styled(
                header,
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            )]));
            for body_line in entry.body.lines() {
                lines.push(Line::from(format!("  {body_line}")));
            }
            if entry.body.is_empty() {
                lines.push(Line::from("  "));
            }
            lines.push(Line::from(""));
        }

        if lines.is_empty() {
            lines.push(Line::from("No messages yet."));
        }

        lines
    }
}

impl ChatTuiApp {
    fn draw_slash_popup(&mut self, frame: &mut ratatui::Frame<'_>, input_area: Rect) {
        let visible_count = self.slash_matches.len().min(6);
        let popup_height = visible_count as u16 + 2;
        let popup_width = input_area.width.min(60);
        let popup_y = input_area.y.saturating_sub(popup_height.saturating_sub(1));
        let popup_area = Rect {
            x: input_area.x,
            y: popup_y,
            width: popup_width,
            height: popup_height,
        };
        self.layout.slash_popup = popup_area;

        let mut lines = Vec::new();
        for (index, entry) in self.slash_matches.iter().take(visible_count).enumerate() {
            let style = if index == self.slash_selected {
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

        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title("Slash"))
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
            Span::styled(
                format!("  {id_tail}"),
                Style::default().fg(Color::DarkGray),
            ),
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
            Span::styled(
                format!("{kind} "),
                Style::default().fg(Color::Magenta),
            ),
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
            Span::styled(
                format!("{:14}", entry.id.as_route_name()),
                name_style,
            ),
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
