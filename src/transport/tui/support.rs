use std::fs;
use std::io;
use std::path::Path;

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

pub(super) fn trim_vec<T>(items: &mut Vec<T>, max_len: usize) {
    if items.len() > max_len {
        let extra = items.len() - max_len;
        items.drain(0..extra);
    }
}

pub(super) fn load_skills(skills_dir: &Path) -> Vec<SkillEntry> {
    let Ok(entries) = fs::read_dir(skills_dir) else {
        return Vec::new();
    };

    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(skill) = load_skill_entry(&path) else {
            continue;
        };
        skills.push(skill);
    }

    skills.sort_by(|left, right| left.name.cmp(&right.name));
    skills
}

fn load_skill_entry(path: &Path) -> Option<SkillEntry> {
    if path.is_dir() {
        return load_skill_directory(path);
    }

    if path.is_file() {
        return load_legacy_skill_file(path);
    }

    None
}

fn load_skill_directory(path: &Path) -> Option<SkillEntry> {
    let skill_md_path = path.join("SKILL.md");
    let Ok(content) = fs::read_to_string(&skill_md_path) else {
        return None;
    };

    let fallback_name = path.file_name()?.to_str()?;
    let parsed = parse_skill_document(&content, fallback_name);
    Some(SkillEntry {
        name: parsed.name,
        path: skill_md_path,
        preview: parsed.description,
        content,
    })
}

fn load_legacy_skill_file(path: &Path) -> Option<SkillEntry> {
    let name = path.file_stem().and_then(|value| value.to_str())?;
    let Ok(content) = fs::read_to_string(path) else {
        return None;
    };
    let parsed = parse_skill_document(&content, name);
    Some(SkillEntry {
        name: parsed.name,
        path: path.to_path_buf(),
        preview: parsed.description,
        content,
    })
}

struct ParsedSkillDocument {
    name: String,
    description: String,
}

fn parse_skill_document(content: &str, fallback_name: &str) -> ParsedSkillDocument {
    let mut name = fallback_name.to_string();
    let mut description = String::new();
    let mut body = content;

    if let Some(rest) = content.strip_prefix("---\n") {
        if let Some((frontmatter, remaining)) = rest.split_once("\n---\n") {
            body = remaining;
            for line in frontmatter.lines() {
                let trimmed = line.trim();
                if let Some(value) = trimmed.strip_prefix("name:") {
                    let candidate = value.trim().trim_matches('"');
                    if !candidate.is_empty() {
                        name = candidate.to_string();
                    }
                }
                if let Some(value) = trimmed.strip_prefix("description:") {
                    let candidate = value.trim().trim_matches('"');
                    if !candidate.is_empty() {
                        description = candidate.to_string();
                    }
                }
            }
        }
    }

    if description.is_empty() {
        description = body
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("skill file")
            .trim()
            .trim_start_matches('#')
            .trim()
            .to_string();
    }

    ParsedSkillDocument { name, description }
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

pub(super) fn extract_agent_mention(input: &str) -> (Option<String>, String) {
    let trimmed = input.trim();
    let Some(first_token) = trimmed.split_whitespace().next() else {
        return (None, String::new());
    };

    if !first_token.starts_with('@') || first_token.len() == 1 {
        return (None, trimmed.to_string());
    }

    let agent = first_token.trim_start_matches('@').to_string();
    let remainder = trimmed[first_token.len()..].trim_start().to_string();
    (Some(agent), remainder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_agent_mention_splits_routed_input() {
        let (agent, content) = extract_agent_mention("@planner summarize this thread");
        assert_eq!(agent.as_deref(), Some("planner"));
        assert_eq!(content, "summarize this thread");
    }

    #[test]
    fn extract_agent_mention_keeps_regular_input() {
        let (agent, content) = extract_agent_mention("hello world");
        assert!(agent.is_none());
        assert_eq!(content, "hello world");
    }

    #[test]
    fn truncate_appends_ellipsis_when_needed() {
        assert_eq!(truncate("abcdef", 3), "abc...");
        assert_eq!(truncate("abc", 3), "abc");
    }

    #[test]
    fn parse_skill_document_uses_frontmatter() {
        let parsed = parse_skill_document(
            "---\nname: explain-code\ndescription: Explain code clearly\n---\n# Body",
            "fallback",
        );
        assert_eq!(parsed.name, "explain-code");
        assert_eq!(parsed.description, "Explain code clearly");
    }
}
