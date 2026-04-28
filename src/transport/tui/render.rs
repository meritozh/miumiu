use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use super::state::{ChatTuiApp, FocusPane, SidebarAction, SidebarActionKind, SIDEBAR_WIDTH};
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
            .constraints([Constraint::Min(40), Constraint::Length(SIDEBAR_WIDTH)])
            .split(outer[1]);

        self.layout.conversation = middle[0];
        self.layout.sidebar = middle[1];
        self.layout.input = outer[2];

        self.draw_status(frame, outer[0]);
        self.draw_conversation(frame, middle[0]);
        self.draw_sidebar(frame, middle[1]);
        self.draw_input(frame, outer[2]);
    }

    fn draw_status(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let skill = self.active_skill.as_deref().unwrap_or("none");
        let agent = self.active_agent.as_deref().unwrap_or("main");
        let status = if self.pending { "streaming" } else { "idle" };
        let focus = match self.focus {
            FocusPane::Conversation => "conversation",
            FocusPane::Input => "input",
            FocusPane::Sidebar => "sidebar",
        };
        let line = Line::from(vec![
            Span::styled(
                "miumiu",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  session {}  status {}  agent {}  skill {}  focus {}",
                self.session.session_id(),
                status,
                agent,
                skill,
                focus
            )),
        ]);
        let help =
            Line::from("Enter send  Tab focus  Mouse click focus  Wheel scroll  Ctrl+C quit");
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

    fn draw_sidebar(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let title = if self.focus == FocusPane::Sidebar {
            "Slash / @ / Skills *"
        } else {
            "Slash / @ / Skills"
        };
        let (lines, actions) = self.sidebar_lines();
        self.layout.sidebar_actions = actions;
        let widget = Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false })
            .scroll((self.sidebar_scroll, 0));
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
            Line::from("/help  /clear  /new  /skills  /skill <name>  /agents  /agent <name>"),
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

    fn sidebar_lines(&self) -> (Vec<Line<'static>>, Vec<SidebarAction>) {
        let mut lines = Vec::new();
        let mut actions = Vec::new();

        lines.push(section_title("Slash Commands"));
        for entry in self.slash_registry.command_entries() {
            let line_index = lines.len();
            lines.push(Line::from(vec![
                Span::styled(format!("/{}", entry.name), Style::default().fg(Color::Cyan)),
                Span::raw(format!("  {}", entry.description)),
            ]));
            actions.push(SidebarAction {
                line_index,
                action: SidebarActionKind::Command(format!("/{}", entry.name)),
            });
        }

        lines.push(Line::from(""));
        lines.push(section_title("Agents"));
        for agent in &self.agents {
            let marker = match self.active_agent.as_deref() == Some(agent.as_str()) {
                true => "*",
                false => " ",
            };
            let line_index = lines.len();
            lines.push(Line::from(format!("{marker} @{agent}")));
            actions.push(SidebarAction {
                line_index,
                action: SidebarActionKind::Agent(agent.clone()),
            });
        }

        lines.push(Line::from(""));
        lines.push(section_title("Skills"));
        if self.skills.is_empty() {
            lines.push(Line::from("No skills found in ~/.miumiu/skills"));
        } else {
            for skill in &self.skills {
                let marker = match self.active_skill.as_deref() == Some(skill.name.as_str()) {
                    true => "*",
                    false => " ",
                };
                let line_index = lines.len();
                lines.push(Line::from(format!(
                    "{marker} {}  {}",
                    skill.name,
                    truncate(&skill.preview, 16)
                )));
                actions.push(SidebarAction {
                    line_index,
                    action: SidebarActionKind::Skill(skill.name.clone()),
                });
            }
        }

        lines.push(Line::from(""));
        lines.push(section_title("Tools"));
        for tool in self.runtime.agent.tool_definitions() {
            let line_index = lines.len();
            lines.push(Line::from(format!(
                "{}  {}",
                tool.name,
                truncate(&tool.description, 16)
            )));
            actions.push(SidebarAction {
                line_index,
                action: SidebarActionKind::Tool(tool.name.clone()),
            });
        }

        lines.push(Line::from(""));
        lines.push(section_title("Activity"));
        if self.activity.is_empty() {
            lines.push(Line::from("No tool or runtime events yet."));
        } else {
            for item in self.activity.iter().rev().take(8).rev() {
                lines.push(Line::from(truncate(item, 30)));
            }
        }

        (lines, actions)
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

fn section_title(title: &str) -> Line<'static> {
    Line::from(vec![Span::styled(
        title.to_string(),
        Style::default()
            .fg(Color::Magenta)
            .add_modifier(Modifier::BOLD),
    )])
}
