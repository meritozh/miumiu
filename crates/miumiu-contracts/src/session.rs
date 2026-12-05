//! Durable conversation records, session events and resident lifecycle.
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::llm::TokenUsage;
use miumiu_core::RunKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub trait Resident: Send + Sync {
    fn active(&self) -> bool;
    fn last_active_seconds(&self) -> u64;
    fn cancel(&self);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

pub const CONVERSATION_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversationDisposition {
    Visible,
    Undone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    Explore,
    Change,
    Web,
    Command,
    Delegate,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub path: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub is_image: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRef {
    pub path: String,
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub is_image: bool,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItemContent {
    UserMessage {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    AssistantMessage {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        tool_call_id: String,
        tool_name: String,
        category: ToolCategory,
        summary: String,
    },
    Command {
        command: String,
        output: String,
        exit_code: Option<i64>,
    },
    Workflow {
        name: String,
        output: Value,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationItemRecord {
    /// Exact original that created this item; readers can expand it in mmdb.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<mmdb::context::RecordPin>,
    pub item_id: String,
    pub sequence: u64,
    pub revision: u64,
    pub status: ConversationStatus,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    pub content: ConversationItemContent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationTurnRecord {
    pub schema_version: u32,
    pub session_id: String,
    pub run_id: String,
    pub run_kind: RunKind,
    pub status: ConversationStatus,
    pub disposition: ConversationDisposition,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    pub error: Option<String>,
    pub items: Vec<ConversationItemRecord>,
}

impl ConversationTurnRecord {
    pub fn for_execution(input: &crate::run::ExecutionInput) -> anyhow::Result<Self> {
        let mut turn = Self::new(&input.run.thread_id, &input.run.run_id, RunKind::Work, "");
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text: input.model_text()?,
        };
        Ok(turn)
    }

    pub fn new(
        session_id: impl Into<String>,
        run_id: impl Into<String>,
        run_kind: RunKind,
        user_text: impl Into<String>,
    ) -> Self {
        let session_id = session_id.into();
        let run_id = run_id.into();
        Self::new_at(
            session_id,
            run_id,
            run_kind,
            user_text,
            chrono::Utc::now().timestamp_millis().max(0) as u64,
        )
    }

    pub fn new_at(
        session_id: String,
        run_id: String,
        run_kind: RunKind,
        user_text: impl Into<String>,
        started_at_ts: u64,
    ) -> Self {
        Self {
            schema_version: CONVERSATION_SCHEMA_VERSION,
            session_id,
            run_id: run_id.clone(),
            run_kind,
            status: ConversationStatus::Running,
            disposition: ConversationDisposition::Visible,
            started_at_ts,
            completed_at_ts: None,
            elapsed_ms: None,
            error: None,
            items: vec![ConversationItemRecord {
                source: None,
                item_id: format!("{run_id}:0"),
                sequence: 0,
                revision: 1,
                status: ConversationStatus::Completed,
                started_at_ts,
                completed_at_ts: Some(started_at_ts),
                content: ConversationItemContent::UserMessage {
                    text: user_text.into(),
                    attachments: Vec::new(),
                },
            }],
        }
    }
}

pub fn mime_type_for_path(path: &Path) -> (Option<String>, bool) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => (Some("image/png".to_string()), true),
        Some("jpg" | "jpeg") => (Some("image/jpeg".to_string()), true),
        Some("gif") => (Some("image/gif".to_string()), true),
        Some("webp") => (Some("image/webp".to_string()), true),
        Some("svg") => (Some("image/svg+xml".to_string()), false),
        Some("pdf") => (Some("application/pdf".to_string()), false),
        Some("md") => (Some("text/markdown".to_string()), false),
        Some("txt" | "log") => (Some("text/plain".to_string()), false),
        Some("json") => (Some("application/json".to_string()), false),
        Some("html" | "htm") => (Some("text/html".to_string()), false),
        Some("csv") => (Some("text/csv".to_string()), false),
        _ => (None, false),
    }
}

fn has_uri_scheme(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

fn decode_file_target(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '<' | '>'));
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:")
        || lower.starts_with("mailto:")
        || lower.starts_with("javascript:")
    {
        return None;
    }
    let without_scheme = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        &trimmed[7..]
    } else if has_uri_scheme(trimmed) {
        return None;
    } else {
        trimmed
    };
    let clean = without_scheme.split('#').next().unwrap_or(without_scheme);
    let decoded = clean.replace("%20", " ");
    (!decoded.is_empty()).then_some(decoded)
}

fn confine_existing_to_canonical_root(candidate: &Path, canonical_root: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return None;
    }
    let combined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    let canonical = std::fs::canonicalize(&combined).ok()?;
    (canonical != canonical_root && canonical.starts_with(canonical_root)).then_some(canonical)
}

fn confine_to_canonical_root(candidate: &Path, canonical_root: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return None;
    }
    if let Some(existing) = confine_existing_to_canonical_root(candidate, canonical_root) {
        return Some(existing);
    }
    let combined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };
    // If the entry itself exists (including a dangling symlink or the root directory),
    // `confine_existing_to_canonical_root` already rejected it.
    if std::fs::symlink_metadata(&combined).is_ok() {
        return None;
    }
    let mut trailing = Vec::new();
    let mut cursor = combined.as_path();
    let canonical_ancestor = loop {
        if let Ok(canon) = std::fs::canonicalize(cursor) {
            break canon;
        }
        let name = cursor.file_name()?;
        trailing.push(name.to_os_string());
        cursor = cursor.parent()?;
    };
    if !canonical_ancestor.starts_with(canonical_root) {
        return None;
    }
    let tail = combined.strip_prefix(cursor).ok()?;
    if tail
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    let mut rebuilt = canonical_ancestor;
    for component in trailing.into_iter().rev() {
        rebuilt.push(component);
    }
    (rebuilt != canonical_root && rebuilt.starts_with(canonical_root)).then_some(rebuilt)
}

/// Resolves an existing path inside `workspace_root`, rejecting any missing path,
/// workspace root itself, `..` traversal, or symlink escaping outside `workspace_root`.
pub fn confine_existing_to_workspace(candidate: &Path, workspace_root: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() || workspace_root.as_os_str().is_empty() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(workspace_root).ok()?;
    if !canonical_root.is_dir() {
        return None;
    }
    confine_existing_to_canonical_root(candidate, &canonical_root)
}

/// Resolves an existing or not-yet-created path inside `workspace_root`, rejecting
/// any path or symlink whose resolved ancestor escapes `workspace_root`.
pub fn confine_to_workspace(candidate: &Path, workspace_root: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() || workspace_root.as_os_str().is_empty() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(workspace_root).ok()?;
    if !canonical_root.is_dir() {
        return None;
    }
    confine_to_canonical_root(candidate, &canonical_root)
}

fn extract_markdown_targets(text: &str) -> Vec<(String, bool)> {
    let mut targets = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b']' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let is_image = {
                let before = &text[..i];
                if let Some(open) = before.rfind('[') {
                    open > 0 && bytes[open - 1] == b'!'
                } else {
                    false
                }
            };
            let start = i + 2;
            if let Some(rel_end) = text[start..].find(')') {
                let raw = text[start..start + rel_end].trim();
                let raw_path = raw
                    .strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                    .unwrap_or(raw);
                if let Some(decoded) = decode_file_target(raw_path) {
                    targets.push((decoded, is_image));
                }
                i = start + rel_end + 1;
                continue;
            }
        }
        i += 1;
    }
    targets
}

fn extract_backtick_targets(text: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('`') else {
            break;
        };
        let snippet = after_open[..close].trim();
        if !snippet.contains('\n') && snippet.len() <= 260 {
            if let Some(decoded) = decode_file_target(snippet) {
                if Path::new(&decoded).extension().is_some() {
                    targets.push(decoded);
                }
            }
        }
        rest = &after_open[close + 1..];
    }
    targets
}

fn push_artifact_candidate(
    raw: &str,
    canonical_workspace_root: &Path,
    require_exists_or_explicit: bool,
    hint_image: bool,
    seen: &mut HashSet<String>,
    out: &mut Vec<ArtifactRef>,
) {
    let Some(decoded) = decode_file_target(raw) else {
        return;
    };
    let candidate = Path::new(&decoded);
    let Some(canonical) = confine_to_canonical_root(candidate, canonical_workspace_root) else {
        return;
    };
    let exists = canonical.is_file();
    if require_exists_or_explicit && !exists && !hint_image {
        return;
    }
    let key = canonical.to_string_lossy().into_owned();
    if !seen.insert(key.clone()) {
        return;
    }
    let name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| decoded.clone());
    let (mime_type, ext_is_image) = mime_type_for_path(&canonical);
    let is_image = ext_is_image || hint_image;
    let kind = if is_image {
        "image".to_string()
    } else {
        "file".to_string()
    };
    out.push(ArtifactRef {
        path: key,
        name,
        kind,
        mime_type,
        is_image,
        exists,
    });
}

pub fn extract_turn_artifacts(
    turn: &ConversationTurnRecord,
    workspace_root: &Path,
) -> Vec<ArtifactRef> {
    let Ok(canonical_root) = std::fs::canonicalize(workspace_root) else {
        return Vec::new();
    };
    if !canonical_root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in &turn.items {
        match &item.content {
            ConversationItemContent::ToolCall {
                tool_name, summary, ..
            } if matches!(tool_name.as_str(), "write" | "edit") => {
                let raw = summary
                    .strip_prefix("Wrote ")
                    .or_else(|| summary.strip_prefix("Edited "))
                    .unwrap_or(summary.as_str());
                let trimmed = raw
                    .strip_suffix(')')
                    .and_then(|_| raw.rfind(" (").map(|idx| &raw[..idx]))
                    .unwrap_or(raw);
                push_artifact_candidate(
                    trimmed,
                    &canonical_root,
                    false,
                    false,
                    &mut seen,
                    &mut out,
                );
            }
            ConversationItemContent::AssistantMessage { text } => {
                for (target, is_image) in extract_markdown_targets(text) {
                    let has_ext = Path::new(&target).extension().is_some();
                    push_artifact_candidate(
                        &target,
                        &canonical_root,
                        !has_ext,
                        is_image,
                        &mut seen,
                        &mut out,
                    );
                }
                for target in extract_backtick_targets(text) {
                    push_artifact_candidate(
                        &target,
                        &canonical_root,
                        true,
                        false,
                        &mut seen,
                        &mut out,
                    );
                }
                for token in text.split_whitespace() {
                    let cleaned = token.trim_matches(|c| {
                        matches!(
                            c,
                            '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '!' | '?'
                        )
                    });
                    if cleaned.ends_with('.') || cleaned.is_empty() {
                        continue;
                    }
                    let cleaned = cleaned.trim_end_matches('.');
                    let ext_ok = Path::new(cleaned)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "pdf" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg"
                                    | "md" | "txt" | "csv" | "json" | "html"
                            )
                        });
                    if ext_ok {
                        push_artifact_candidate(
                            cleaned,
                            &canonical_root,
                            true,
                            false,
                            &mut seen,
                            &mut out,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ConversationEvent {
    TurnStarted {
        session_id: String,
        run_id: String,
        turn: ConversationTurnRecord,
    },
    ItemStarted {
        session_id: String,
        run_id: String,
        item: ConversationItemRecord,
    },
    ItemDelta {
        session_id: String,
        run_id: String,
        item_id: String,
        revision: u64,
        delta: String,
    },
    ItemCompleted {
        session_id: String,
        run_id: String,
        item: ConversationItemRecord,
    },
    TurnCompleted {
        session_id: String,
        run_id: String,
        status: ConversationStatus,
        completed_at_ts: u64,
        error: Option<String>,
        usage: Option<TokenUsage>,
    },
}

impl ConversationEvent {
    pub fn session_id(&self) -> &str {
        match self {
            Self::TurnStarted { session_id, .. }
            | Self::ItemStarted { session_id, .. }
            | Self::ItemDelta { session_id, .. }
            | Self::ItemCompleted { session_id, .. }
            | Self::TurnCompleted { session_id, .. } => session_id,
        }
    }

    pub fn run_id(&self) -> &str {
        match self {
            Self::TurnStarted { run_id, .. }
            | Self::ItemStarted { run_id, .. }
            | Self::ItemDelta { run_id, .. }
            | Self::ItemCompleted { run_id, .. }
            | Self::TurnCompleted { run_id, .. } => run_id,
        }
    }

    pub fn is_boundary(&self) -> bool {
        !matches!(self, Self::ItemDelta { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_turn_artifacts_collects_markdown_tool_and_prose_files_without_dups() {
        let dir = std::env::temp_dir().join(format!("miumiu-artifacts-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("A week in Paris.pdf");
        let img = dir.join("paris-map.png");
        let report = dir.join("notes.md");
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        std::fs::write(&img, b"png").unwrap();
        std::fs::write(&report, b"# Notes").unwrap();

        let mut turn = ConversationTurnRecord::new("s1", "r1", RunKind::Chat, "Plan trip");
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 10,
            completed_at_ts: Some(12),
            content: ConversationItemContent::ToolCall {
                tool_call_id: "c1".into(),
                tool_name: "write".into(),
                category: ToolCategory::Change,
                summary: "Wrote notes.md (7 chars)".into(),
            },
        });
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:2".into(),
            sequence: 2,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 12,
            completed_at_ts: Some(15),
            content: ConversationItemContent::AssistantMessage {
                text: concat!(
                    "Open [A week in Paris.pdf](file://A%20week%20in%20Paris.pdf) and ",
                    "ignore [site](https://example.com/a.pdf). ",
                    "![Map](paris-map.png) and `notes.md` and missing.pdf."
                )
                .into(),
            },
        });

        let artifacts = extract_turn_artifacts(&turn, &dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(artifacts.len(), 3);

        assert_eq!(artifacts[0].name, "notes.md");
        assert_eq!(artifacts[0].kind, "file");
        assert_eq!(artifacts[0].mime_type.as_deref(), Some("text/markdown"));
        assert!(artifacts[0].exists);

        assert_eq!(artifacts[1].name, "A week in Paris.pdf");
        assert_eq!(artifacts[1].kind, "file");
        assert_eq!(artifacts[1].mime_type.as_deref(), Some("application/pdf"));
        assert!(!artifacts[1].is_image);
        assert!(artifacts[1].exists);

        assert_eq!(artifacts[2].name, "paris-map.png");
        assert_eq!(artifacts[2].kind, "image");
        assert_eq!(artifacts[2].mime_type.as_deref(), Some("image/png"));
        assert!(artifacts[2].is_image);
        assert!(artifacts[2].exists);
    }

    #[test]
    fn extract_turn_artifacts_and_confinement_reject_paths_outside_workspace() {
        let base = std::env::temp_dir().join(format!("miumiu-confine-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let inside_png = ws.join("inside.png");
        let outside_png = outside.join("secret.png");
        let outside_svg = outside.join("secret.svg");
        let outside_txt = outside.join("secret.txt");
        std::fs::write(&inside_png, b"png").unwrap();
        std::fs::write(&outside_png, b"secret-png").unwrap();
        std::fs::write(&outside_svg, b"<svg/>").unwrap();
        std::fs::write(&outside_txt, b"secret-text").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_png, ws.join("link-file.png")).unwrap();
            std::os::unix::fs::symlink(&outside, ws.join("link-dir")).unwrap();
        }

        let mut turn = ConversationTurnRecord::new("s1", "r1", RunKind::Chat, "Check files");
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 10,
            completed_at_ts: Some(12),
            content: ConversationItemContent::ToolCall {
                tool_call_id: "c1".into(),
                tool_name: "write".into(),
                category: ToolCategory::Change,
                summary: format!("Wrote {} (11 chars)", outside_txt.display()),
            },
        });
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:2".into(),
            sequence: 2,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 12,
            completed_at_ts: Some(15),
            content: ConversationItemContent::AssistantMessage {
                text: format!(
                    concat!(
                        "![Inside](inside.png) ",
                        "![OutsideAbs]({}) ",
                        "![OutsideSvg]({}) ",
                        "![OutsideFileUri](FILE://{}) ",
                        "![MissingOutside](/definitely-outside-missing.png) ",
                        "[Traversal](../outside/secret.txt) ",
                        "`{}` ",
                        "![SymFile](link-file.png) ",
                        "[SymDir](link-dir/secret.txt)"
                    ),
                    outside_png.display(),
                    outside_svg.display(),
                    outside_png.display(),
                    outside_txt.display(),
                ),
            },
        });

        let artifacts = extract_turn_artifacts(&turn, &ws);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].name, "inside.png");

        assert!(confine_existing_to_workspace(Path::new("inside.png"), &ws).is_some());
        assert!(confine_existing_to_workspace(&inside_png, &ws).is_some());
        assert!(confine_existing_to_workspace(&ws, &ws).is_none());
        assert!(confine_existing_to_workspace(&outside_png, &ws).is_none());
        assert!(confine_existing_to_workspace(Path::new("../outside/secret.png"), &ws).is_none());
        assert!(confine_existing_to_workspace(Path::new("missing.png"), &ws).is_none());
        assert!(confine_to_workspace(Path::new("new-inside.png"), &ws).is_some());
        assert!(confine_to_workspace(Path::new("../outside/new.png"), &ws).is_none());
        #[cfg(unix)]
        {
            assert!(confine_existing_to_workspace(Path::new("link-file.png"), &ws).is_none());
            assert!(confine_existing_to_workspace(Path::new("link-dir/secret.txt"), &ws).is_none());
            assert!(confine_to_workspace(Path::new("link-dir/new.txt"), &ws).is_none());
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn conversation_records_deserialize_without_new_optional_fields() {
        let legacy_json = serde_json::json!({
            "schemaVersion": 1,
            "sessionId": "s1",
            "runId": "r1",
            "runKind": "chat",
            "status": "completed",
            "disposition": "visible",
            "startedAtTs": 100,
            "completedAtTs": 110,
            "error": null,
            "items": [{
                "itemId": "r1:0",
                "sequence": 0,
                "revision": 1,
                "status": "completed",
                "startedAtTs": 100,
                "completedAtTs": 100,
                "content": {
                    "type": "user_message",
                    "text": "hello"
                }
            }]
        });
        let turn: ConversationTurnRecord = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(turn.elapsed_ms, None);
        match &turn.items[0].content {
            ConversationItemContent::UserMessage { text, attachments } => {
                assert_eq!(text, "hello");
                assert!(attachments.is_empty());
            }
            other => panic!("unexpected content: {other:?}"),
        }
    }

    #[test]
    fn decode_file_target_and_extract_artifacts_handle_multibyte_utf8_boundaries() {
        assert_eq!(
            decode_file_target("中文图片.png").as_deref(),
            Some("中文图片.png")
        );
        assert_eq!(
            decode_file_target("ab中文图片.png").as_deref(),
            Some("ab中文图片.png")
        );
        assert_eq!(
            decode_file_target("file://中文图片.png").as_deref(),
            Some("中文图片.png")
        );
        assert_eq!(
            decode_file_target("FILE://中文图片.png").as_deref(),
            Some("中文图片.png")
        );

        let base = std::env::temp_dir().join(format!("miumiu-utf8-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let zh_img = ws.join("中文图片.png");
        let ab_zh_img = ws.join("ab中文图片.png");
        let zh_doc = ws.join("行程说明.md");
        let outside_zh = outside.join("中文外部.png");
        std::fs::write(&zh_img, b"png").unwrap();
        std::fs::write(&ab_zh_img, b"png").unwrap();
        std::fs::write(&zh_doc, b"# notes").unwrap();
        std::fs::write(&outside_zh, b"secret").unwrap();

        let mut turn = ConversationTurnRecord::new("s1", "r1", RunKind::Chat, "查看中文文件");
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:1".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 10,
            completed_at_ts: Some(12),
            content: ConversationItemContent::ToolCall {
                tool_call_id: "c1".into(),
                tool_name: "write".into(),
                category: ToolCategory::Change,
                summary: "Wrote 行程说明.md (7 chars)".into(),
            },
        });
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "r1:2".into(),
            sequence: 2,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 12,
            completed_at_ts: Some(15),
            content: ConversationItemContent::AssistantMessage {
                text: format!(
                    "![图](中文图片.png) [连接](FILE://中文图片.png) `ab中文图片.png` ![外部](../outside/中文外部.png) {}",
                    outside_zh.display()
                ),
            },
        });

        let artifacts = extract_turn_artifacts(&turn, &ws);
        let names: Vec<&str> = artifacts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["行程说明.md", "中文图片.png", "ab中文图片.png"]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
