use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::skills::SkillPackage;
use anyhow::Result;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::Terminal;

use super::state::{SkillEntry, TuiTerminal};

pub(super) fn setup_terminal() -> Result<TuiTerminal> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

pub(super) fn restore_terminal(terminal: &mut TuiTerminal) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

pub(super) fn rect_contains(rect: Rect, position: (u16, u16)) -> bool {
    let (x, y) = position;
    x >= rect.x
        && x < rect.x.saturating_add(rect.width)
        && y >= rect.y
        && y < rect.y.saturating_add(rect.height)
}

pub(super) fn truncate(text: &str, width: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(width).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Approximate terminal display width: ASCII chars occupy one column, while
/// CJK and other wide characters occupy two. Used for cursor positioning in
/// the input line so the cursor lands under the right visual column.
pub(super) fn display_width(text: &str) -> usize {
    text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// Word-aware text wrapping: break at spaces when possible so words aren't
/// split mid-character. Falls back to hard-breaking only when a single word
/// is wider than `max_width`. Returns one string per visual line.
pub(super) fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 {
        return text.split('\n').map(|s| s.to_string()).collect();
    }

    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_width = 0;

        for word in paragraph.split(' ') {
            let word_width = display_width(word);
            if word_width > max_width {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    current_width = 0;
                }
                for character in word.chars() {
                    let character_width = display_width(&character.to_string());
                    if current_width > 0 && current_width + character_width > max_width {
                        lines.push(std::mem::take(&mut current));
                        current_width = 0;
                    }
                    current.push(character);
                    current_width += character_width;
                }
            } else if current_width == 0 {
                current.push_str(word);
                current_width = word_width;
            } else if current_width + 1 + word_width <= max_width {
                current.push(' ');
                current.push_str(word);
                current_width += 1 + word_width;
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
                current_width = word_width;
            }
        }

        lines.push(current);
    }

    lines
}

pub(super) fn trim_vec<T>(items: &mut Vec<T>, max_len: usize) {
    if items.len() > max_len {
        let extra = items.len() - max_len;
        items.drain(0..extra);
    }
}

pub(super) fn load_skill_entries(packages: &[SkillPackage]) -> Vec<SkillEntry> {
    let mut skills = packages
        .iter()
        .filter_map(|package| {
            let skill_md_path = if let Some(boundary_root) = &package.boundary_root {
                let path = fs::canonicalize(&package.skill_md_path).ok()?;
                if !path.starts_with(boundary_root) || !path.is_file() {
                    return None;
                }
                path
            } else {
                PathBuf::from(&package.skill_md_path)
            };
            let content = fs::read_to_string(&skill_md_path).ok()?;
            Some(SkillEntry {
                name: if package.invocation_name.is_empty() {
                    package.name.clone()
                } else {
                    package.invocation_name.clone()
                },
                path: skill_md_path,
                preview: skill_preview(package, &content),
                content,
            })
        })
        .collect::<Vec<_>>();
    skills.sort_by(|left, right| left.name.cmp(&right.name));
    skills
}

fn skill_preview(package: &SkillPackage, content: &str) -> String {
    if !package.description.is_empty() {
        return package.description.clone();
    }

    let body = content
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(_, body)| body))
        .unwrap_or(content);

    body.lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("skill package")
        .trim()
        .trim_start_matches('#')
        .trim()
        .to_string()
}

pub(super) fn load_agents(agents_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(agents_dir) else {
        return vec!["main".to_string()];
    };

    let mut agents = vec!["main".to_string()];
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if !agents.iter().any(|agent| agent == name) {
            agents.push(name.to_string());
        }
    }
    agents.sort();
    agents
}

pub(super) fn extract_agent_mention(input: &str, agents: &[String]) -> (Option<String>, String) {
    let trimmed = input.trim();
    let Some(first_token) = trimmed.split_whitespace().next() else {
        return (None, String::new());
    };

    if !first_token.starts_with('@') || first_token.len() == 1 {
        return (None, trimmed.to_string());
    }

    let agent = first_token.trim_start_matches('@').to_string();
    if !agents.iter().any(|candidate| candidate == &agent) {
        return (None, trimmed.to_string());
    }

    let remainder = trimmed[first_token.len()..].trim_start().to_string();
    (Some(agent), remainder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_agent_mention_splits_routed_input() {
        let agents = vec!["main".to_string(), "planner".to_string()];
        let (agent, content) = extract_agent_mention("@planner summarize this thread", &agents);
        assert_eq!(agent.as_deref(), Some("planner"));
        assert_eq!(content, "summarize this thread");
    }

    #[test]
    fn extract_agent_mention_keeps_regular_input() {
        let agents = vec!["main".to_string()];
        let (agent, content) = extract_agent_mention("hello world", &agents);
        assert!(agent.is_none());
        assert_eq!(content, "hello world");
    }

    #[test]
    fn extract_agent_mention_keeps_file_reference_input() {
        let agents = vec!["main".to_string()];
        let (agent, content) = extract_agent_mention("@Cargo.toml explain this", &agents);
        assert!(agent.is_none());
        assert_eq!(content, "@Cargo.toml explain this");
    }

    #[test]
    fn truncate_appends_ellipsis_when_needed() {
        assert_eq!(truncate("abcdef", 3), "abc...");
        assert_eq!(truncate("abc", 3), "abc");
    }

    #[test]
    fn display_width_counts_ascii_and_wide_chars() {
        assert_eq!(display_width("hello"), 5);
        assert_eq!(display_width("你好"), 4);
        assert_eq!(display_width("hi你"), 4);
        assert_eq!(display_width(""), 0);
    }

    #[test]
    fn wrap_text_breaks_at_word_boundaries() {
        let lines = wrap_text("hello world foo", 8);
        assert_eq!(lines, vec!["hello", "world", "foo"]);
    }

    #[test]
    fn wrap_text_handles_long_words() {
        let lines = wrap_text("supercalifragilistic", 5);
        assert_eq!(lines, vec!["super", "calif", "ragil", "istic"]);
    }

    #[test]
    fn wrap_text_preserves_empty_lines() {
        let lines = wrap_text("a\n\nb", 10);
        assert_eq!(lines, vec!["a", "", "b"]);
    }

    #[test]
    fn wrap_text_counts_cjk_width() {
        // Each CJK char counts as width 2, so "你好" = width 4 fits on one
        // line, then "世界" wraps to the next.
        let lines = wrap_text("你好 世界", 4);
        assert_eq!(lines, vec!["你好", "世界"]);
    }

    #[test]
    fn load_skill_entries_uses_loaded_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_md_path = tmp.path().join("demo").join("SKILL.md");
        fs::create_dir_all(skill_md_path.parent().unwrap()).unwrap();
        fs::write(&skill_md_path, "---\nname: Demo\n---\n# Demo body").unwrap();

        let entries = load_skill_entries(&[SkillPackage {
            id: "demo".to_string(),
            invocation_name: "Demo".to_string(),
            name: "Demo".to_string(),
            description: "Demo skill".to_string(),
            root_path: tmp.path().join("demo").to_string_lossy().to_string(),
            skill_md_path: skill_md_path.to_string_lossy().to_string(),
            boundary_root: None,
            scripts: Vec::new(),
        }]);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Demo");
        assert_eq!(entries[0].preview, "Demo skill");
    }
}
