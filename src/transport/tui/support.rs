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
use ratatui::Terminal;

use super::state::{SkillEntry, TuiTerminal};

pub(crate) fn setup_terminal() -> Result<TuiTerminal> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

pub(crate) fn restore_terminal(terminal: &mut TuiTerminal) -> Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    Ok(())
}

pub(crate) fn char_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

pub(crate) fn neutralize_markdown_fence(text: &str) -> String {
    text.replace("```", "`\\`\\`")
}

pub(crate) fn truncate(text: &str, width: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(width).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Terminal-cell width used by wrapping, truncation, and cursor placement.
pub(crate) fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

pub(crate) fn trim_vec<T>(items: &mut Vec<T>, max_len: usize) {
    if items.len() > max_len {
        let extra = items.len() - max_len;
        items.drain(0..extra);
    }
}

pub(crate) fn load_skill_entries(packages: &[SkillPackage]) -> Vec<SkillEntry> {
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

pub(crate) fn load_agents(agents_dir: &Path) -> Vec<String> {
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

pub(crate) fn extract_agent_mention(input: &str, agents: &[String]) -> (Option<String>, String) {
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
pub(crate) fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
    buf.content.iter().map(|cell| cell.symbol()).collect()
}

#[cfg(test)]
pub(crate) fn lines_text(lines: Vec<ratatui::text::Line<'_>>) -> Vec<String> {
    lines
        .into_iter()
        .map(|l| l.spans.into_iter().map(|s| s.content.into_owned()).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_agent_mention_and_width_helpers() {
        let agents = vec!["main".into(), "planner".into()];
        assert_eq!(
            extract_agent_mention("@planner summarize", &agents),
            (Some("planner".into()), "summarize".into())
        );
        for regular in ["hello world", "@Cargo.toml explain this"] {
            assert_eq!(extract_agent_mention(regular, &agents), (None, regular.into()));
        }
        assert_eq!(truncate("abcdef", 3), "abc...");
        assert_eq!(truncate("abc", 3), "abc");
        for (s, w) in [("hello", 5), ("你好", 4), ("hi你", 4), ("─", 1), ("e\u{301}", 1), ("", 0)] {
            assert_eq!(display_width(s), w);
        }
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
