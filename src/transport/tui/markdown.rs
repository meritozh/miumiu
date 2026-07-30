use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::support::display_width;

pub(super) fn markdown_lines(
    markdown: &str,
    width: usize,
    base_style: Style,
) -> Vec<Line<'static>> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    let mut renderer = MarkdownRenderer::new(width.max(1), base_style);
    for event in Parser::new_ext(markdown, options) {
        renderer.event(event);
    }
    renderer.finish()
}

struct MarkdownRenderer {
    width: usize,
    base_style: Style,
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    current_width: usize,
    strong_depth: usize,
    emphasis_depth: usize,
    strike_depth: usize,
    code_depth: usize,
    heading: Option<HeadingLevel>,
    quote_depth: usize,
    list_stack: Vec<Option<u64>>,
    link_destinations: Vec<String>,
    image_destinations: Vec<String>,
    table_cell: usize,
}

impl MarkdownRenderer {
    fn new(width: usize, base_style: Style) -> Self {
        Self {
            width,
            base_style,
            lines: Vec::new(),
            current: Vec::new(),
            current_width: 0,
            strong_depth: 0,
            emphasis_depth: 0,
            strike_depth: 0,
            code_depth: 0,
            heading: None,
            quote_depth: 0,
            list_stack: Vec::new(),
            link_destinations: Vec::new(),
            image_destinations: Vec::new(),
            table_cell: 0,
        }
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.push_text(&sanitize(&text), self.style()),
            Event::Code(code) => {
                let style = self
                    .style()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::DIM);
                self.push_text(&sanitize(&code), style);
            }
            Event::InlineMath(math) => {
                let style = self.style().fg(Color::LightCyan);
                self.push_text(&format!("${}$", sanitize(&math)), style);
            }
            Event::DisplayMath(math) => {
                self.block_start();
                let style = self.style().fg(Color::LightCyan);
                self.push_text(&format!("$${}$$", sanitize(&math)), style);
                self.newline();
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let style = self.style().fg(Color::DarkGray);
                self.push_text(&sanitize(&html), style);
            }
            Event::FootnoteReference(label) => {
                let style = self.style().fg(Color::LightBlue);
                self.push_text(&format!("[^{}]", sanitize(&label)), style);
            }
            Event::SoftBreak => self.push_text(" ", self.style()),
            Event::HardBreak => self.newline(),
            Event::Rule => {
                self.block_start();
                self.push_text(&"-".repeat(self.width), self.style().fg(Color::DarkGray));
                self.newline();
            }
            Event::TaskListMarker(checked) => {
                self.push_text(if checked { "[x] " } else { "[ ] " }, self.style());
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.current.is_empty() && self.quote_depth > 0 {
                    self.push_quote_prefix();
                }
            }
            Tag::Heading { level, .. } => {
                self.block_start();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.block_start();
                self.quote_depth += 1;
                self.push_quote_prefix();
            }
            Tag::CodeBlock(kind) => {
                self.block_start();
                let language = match kind {
                    CodeBlockKind::Indented => String::new(),
                    CodeBlockKind::Fenced(language) => sanitize(&language),
                };
                self.push_text(&format!("```{language}"), self.style().fg(Color::DarkGray));
                self.newline();
                self.code_depth += 1;
            }
            Tag::List(first) => {
                self.block_start();
                self.list_stack.push(first);
            }
            Tag::Item => {
                if !self.current.is_empty() {
                    self.newline();
                }
                let depth = self.list_stack.len().saturating_sub(1);
                let marker = match self.list_stack.last_mut() {
                    Some(Some(next)) => {
                        let marker = format!("{next}. ");
                        *next = next.saturating_add(1);
                        marker
                    }
                    _ => "- ".to_string(),
                };
                self.push_text(&format!("{}{marker}", "  ".repeat(depth)), self.style());
            }
            Tag::Table(_) => {
                self.block_start();
                self.table_cell = 0;
            }
            Tag::TableHead | Tag::TableRow => {
                if !self.current.is_empty() {
                    self.newline();
                }
                self.table_cell = 0;
                self.push_text("| ", self.style().fg(Color::DarkGray));
            }
            Tag::TableCell => {
                if self.table_cell > 0 {
                    self.push_text(" | ", self.style().fg(Color::DarkGray));
                }
                self.table_cell += 1;
            }
            Tag::Emphasis => self.emphasis_depth += 1,
            Tag::Strong => self.strong_depth += 1,
            Tag::Strikethrough => self.strike_depth += 1,
            Tag::Link { dest_url, .. } => {
                self.link_destinations.push(sanitize(&dest_url));
            }
            Tag::Image { dest_url, .. } => {
                self.image_destinations.push(sanitize(&dest_url));
                self.push_text("[image: ", self.style().fg(Color::LightBlue));
            }
            Tag::HtmlBlock => self.block_start(),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.paragraph_end(),
            TagEnd::Heading(_) => {
                self.heading = None;
                self.newline();
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.paragraph_end();
            }
            TagEnd::CodeBlock => {
                self.code_depth = self.code_depth.saturating_sub(1);
                if !self.current.is_empty() {
                    self.newline();
                }
                self.push_text("```", self.style().fg(Color::DarkGray));
                self.newline();
            }
            TagEnd::List(_) => {
                self.list_stack.pop();
                self.paragraph_end();
            }
            TagEnd::Item => {
                if !self.current.is_empty() {
                    self.newline();
                }
            }
            TagEnd::TableHead | TagEnd::TableRow => {
                self.push_text(" |", self.style().fg(Color::DarkGray));
                self.newline();
            }
            TagEnd::Table => self.paragraph_end(),
            TagEnd::Emphasis => self.emphasis_depth = self.emphasis_depth.saturating_sub(1),
            TagEnd::Strong => self.strong_depth = self.strong_depth.saturating_sub(1),
            TagEnd::Strikethrough => self.strike_depth = self.strike_depth.saturating_sub(1),
            TagEnd::Link => {
                if let Some(destination) = self.link_destinations.pop() {
                    self.push_text(
                        &format!(" <{destination}>"),
                        self.style()
                            .fg(Color::LightBlue)
                            .add_modifier(Modifier::UNDERLINED),
                    );
                }
            }
            TagEnd::Image => {
                if let Some(destination) = self.image_destinations.pop() {
                    self.push_text(
                        &format!("] <{destination}>"),
                        self.style().fg(Color::LightBlue),
                    );
                }
            }
            TagEnd::HtmlBlock => self.paragraph_end(),
            _ => {}
        }
    }

    fn style(&self) -> Style {
        let mut style = self.base_style;
        if self.strong_depth > 0 || self.heading.is_some() {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.emphasis_depth > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        if self.strike_depth > 0 {
            style = style.add_modifier(Modifier::CROSSED_OUT);
        }
        if self.code_depth > 0 {
            style = style.fg(Color::LightCyan);
        }
        if self.heading.is_some() {
            style = style.fg(Color::LightCyan);
        }
        style
    }

    fn block_start(&mut self) {
        if !self.current.is_empty() {
            self.newline();
        }
    }

    fn paragraph_end(&mut self) {
        if !self.current.is_empty() {
            self.newline();
        }
    }

    fn push_quote_prefix(&mut self) {
        if self.quote_depth > 0 {
            self.push_text(
                &format!("{} ", "|".repeat(self.quote_depth)),
                self.style().fg(Color::DarkGray),
            );
        }
    }

    fn push_text(&mut self, text: &str, style: Style) {
        for character in text.chars() {
            if character == '\n' {
                self.newline();
                if self.quote_depth > 0 {
                    self.push_quote_prefix();
                }
                continue;
            }
            let character_width = display_width(&character.to_string()).max(1);
            if self.current_width > 0 && self.current_width + character_width > self.width {
                self.newline();
            }
            if let Some(last) = self.current.last_mut().filter(|span| span.style == style) {
                last.content.to_mut().push(character);
            } else {
                self.current
                    .push(Span::styled(character.to_string(), style));
            }
            self.current_width += character_width;
        }
    }

    fn newline(&mut self) {
        self.lines
            .push(Line::from(std::mem::take(&mut self.current)));
        self.current_width = 0;
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        if !self.current.is_empty() {
            self.newline();
        }
        while self.lines.first().is_some_and(|line| line.spans.is_empty()) {
            self.lines.remove(0);
        }
        while self.lines.last().is_some_and(|line| line.spans.is_empty()) {
            self.lines.pop();
        }
        if self.lines.is_empty() {
            self.lines.push(Line::default());
        }
        self.lines
    }
}

fn sanitize(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => output.push('\n'),
            '\t' => output.push_str("    "),
            '\u{1b}' => output.push_str("^["),
            character if character.is_control() => {}
            character => output.push(character),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: Vec<Line<'static>>) -> Vec<String> {
        lines
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.into_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn renders_common_markdown_without_raw_markers() {
        let lines = text(markdown_lines(
            "# Title\n\n- **bold**\n- [x] done\n\n`code` and [link](https://example.com)",
            80,
            Style::default(),
        ));
        let joined = lines.join("\n");
        assert!(joined.contains("Title"));
        assert!(joined.contains("- bold"));
        assert!(joined.contains("- [x] done"));
        assert!(joined.contains("code and link <https://example.com>"));
        assert!(!joined.contains("**"));
    }

    #[test]
    fn wraps_cjk_urls_and_neutralizes_terminal_controls() {
        let lines = text(markdown_lines(
            "你好你好 https://example.com/very/long/path\u{1b}[31m",
            10,
            Style::default(),
        ));
        assert!(lines.iter().all(|line| display_width(line) <= 10));
        assert!(lines.join("").contains("^[[31m"));
    }

    #[test]
    fn renders_tables_and_image_metadata() {
        let lines = text(markdown_lines(
            "| A | B |\n|---|---|\n| 1 | 2 |\n\n![plot](plot.png)",
            80,
            Style::default(),
        ));
        let joined = lines.join("\n");
        assert!(joined.contains("| A | B |"));
        assert!(joined.contains("[image: plot] <plot.png>"));
    }
}
