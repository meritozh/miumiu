//! Memory wire types for the owner's controls (`/v1/memories`), and
//! secret-shaped text detection kept for the memory distiller planned in M3 so
//! memory content can be withheld before it reaches a model provider.

use mmdb::OperationId;
use serde::{Deserialize, Serialize};

/// What a memory is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryClass {
    /// About the owner: put ahead of every chat.
    Personal,
    /// About the world: recalled when it matches the conversation.
    Knowledge,
}

/// Who wrote a memory's latest revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryOrigin {
    /// Distilled from conversations.
    Distilled,
    /// Written or rewritten by the owner.
    Owner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryState {
    Active,
    /// Forgotten: no longer listed or recalled.
    Forgotten,
}

/// A memory at its latest revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryView {
    pub id: String,
    pub revision: u64,
    pub class: MemoryClass,
    pub origin: MemoryOrigin,
    pub state: MemoryState,
    pub text: String,
    pub revised_at_ms: i64,
    pub source_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPage {
    pub memories: Vec<MemoryView>,
    /// Pass back as `cursor` for the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// Whether new memories are being distilled from conversations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distillation: Option<DistillationState>,
}

/// Whether the daemon distills memories from conversations right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DistillationState {
    Active,
    /// `memory.distill.enabled` is false.
    Disabled,
    /// No route is trusted with conversation content: neither `llm.routing.memory`
    /// nor `general` goes to the chat provider or a provider listed in
    /// `llm.memoryInference.trustedProviders`.
    Unrouted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryListQuery {
    /// Both classes, personal first, when absent.
    #[serde(default)]
    pub class: Option<MemoryClass>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// What has become of the history record a memory came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceState {
    Available,
    /// Its session expired: the record stands, its text is gone.
    Expired,
    Purged,
}

impl MemorySourceState {
    /// What to show instead of an excerpt, if anything.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::Expired => Some("原文已过期"),
            Self::Purged => Some("已清除"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySourceView {
    pub session_id: String,
    pub sequence: u64,
    pub state: MemorySourceState,
    /// The start of the original's text while it is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDetail {
    pub memory: MemoryView,
    pub sources: Vec<MemorySourceView>,
}

/// `POST /v1/memories`: a memory the owner writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewMemoryRequest {
    pub class: MemoryClass,
    pub text: String,
    /// Retrying with the same id returns the first result.
    #[serde(default)]
    pub operation_id: Option<OperationId>,
}

/// `PATCH /v1/memories/{id}`: the owner's rewrite, a new revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditMemoryRequest {
    pub text: String,
    /// Refuse with 409 unless this is still the latest revision.
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub operation_id: Option<OperationId>,
}

/// Query of `DELETE /v1/memories/{id}`: forget a memory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForgetMemoryQuery {
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub operation_id: Option<OperationId>,
}

/// `POST /v1/memories/clear`: every distilled memory is forgotten; the
/// owner's own stay. Repeating it forgets what was distilled since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearMemoriesResponse {
    pub forgotten: usize,
}


pub const SENSITIVE_ITEM_WITHHELD: &str = "[sensitive item withheld]";

pub fn text_looks_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const STRUCTURED_MARKERS: [&str; 36] = [
        "_secret_",
        "_private_",
        "_sensitive_",
        "do_not_leak",
        "dont_leak",
        "password=",
        "password:",
        "password is ",
        "passphrase=",
        "passphrase:",
        "seed phrase",
        "pin=",
        "pin:",
        "otp=",
        "otp:",
        "api_key",
        "api-key",
        "apikey",
        "api key",
        "client_secret",
        "access_token",
        "refresh_token",
        "session_token",
        "token=",
        "token:",
        "authorization:",
        "authorization=",
        "bearer ",
        "private key",
        "private_key",
        "secret key",
        "credential:",
        "credential=",
        "secret:",
        "secret=",
        "secret is ",
    ];
    if STRUCTURED_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
        || lower.contains("-----begin ")
    {
        return true;
    }

    text.split(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    })
    .any(secret_shaped_token)
}

fn secret_shaped_token(token: &str) -> bool {
    let token = token.trim_matches(|character: char| matches!(character, ':' | '=' | '.'));
    let lower = token.to_ascii_lowercase();
    if (lower.starts_with("sk-") && token.len() >= 12)
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("glpat-")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("npm_")
        || lower.starts_with("pypi-")
        || lower.starts_with("hf_")
        || token.starts_with("AIza")
        || (token.starts_with("AKIA") && token.len() >= 16)
    {
        return true;
    }
    token.len() >= 24
        && token.starts_with("eyJ")
        && token.bytes().filter(|byte| *byte == b'.').count() >= 2
}

pub fn label_looks_sensitive(label: &str) -> bool {
    let normalized = label
        .replace("~1", "/")
        .replace("~0", "~")
        .to_ascii_lowercase()
        .replace(['/', '~', '_', '-'], "");
    ["secret", "password", "token", "authorization", "credential", "apikey", "private"]
        .iter()
        .any(|marker| normalized.contains(marker))
}

pub fn provider_safe_text(text: &str) -> String {
    if text_looks_sensitive(text) {
        SENSITIVE_ITEM_WITHHELD.to_string()
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_shaped_text_is_withheld_and_ordinary_text_passes() {
        for value in [
            "password=hunter2", "Authorization: Bearer abcdef", "sk-live-1234567890",
            "ghp_1234567890abcdef", "-----BEGIN PRIVATE KEY-----", "DO_NOT_LEAK_217d3b05",
        ] {
            assert!(text_looks_sensitive(value), "missed `{value}`");
            assert_eq!(provider_safe_text(value), SENSITIVE_ITEM_WITHHELD);
        }
        assert!(!text_looks_sensitive("The user prefers jasmine tea"));
        assert_eq!(provider_safe_text("The user prefers jasmine tea"), "The user prefers jasmine tea");
        assert!(label_looks_sensitive("client_secret") && !label_looks_sensitive("title"));
    }
}
