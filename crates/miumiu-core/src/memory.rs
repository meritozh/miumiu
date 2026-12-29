//! Distillation status and checks for sensitive text.
pub mod tools;
use serde::{Deserialize, Serialize};

/// Whether the daemon distills memories from conversations right now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DistillationState {
    Active(DistillationHealth),
    /// `memory.distill.enabled` is false.
    Disabled,
    /// No route is trusted with conversation content: neither `llm.routing.memory`
    /// nor `general` goes to the chat model's owner or an owner listed in
    /// `llm.memoryInference.trustedOwners`.
    Unrouted,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistillationHealth {
    /// Last committed round whose proposal came from the model.
    pub last_success_ms: Option<u64>,
    pub failure: Option<DistillationFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DistillationFailure {
    /// Monotonic streak identity for the lifetime of the worker.
    pub since_ms: u64,
    pub kind: DistillationErrorKind,
    /// Sessions deferred for retry, possibly zero if listing failed.
    pub sessions: u32,
    pub next_retry_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DistillationErrorKind {
    Service,
    Rejected,
    Reply,
    Route,
    Storage,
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
