//! History trimming and local-compaction helpers that operate purely on rig
//! `Message` values. Moved from `src/agent/core.rs` (Phase 3a) so the shared
//! agent-loop driver in this crate can reuse them without depending on the
//! root package. The root agent core keeps re-exporting these through the
//! same single source of truth.

use rig_core::completion::message::{AssistantContent, ToolResultContent, UserContent};
use rig_core::completion::Message as RigMessage;

use miumiu_contracts::llm::UsageEstimate;

use crate::convert::is_orphan_tool_result;

/// Keep at most `max` history messages, dropping from the front. Then drop any
/// leading orphaned tool-result messages so the trimmed history never starts
/// with a tool result lacking its originating tool call.
pub fn trim_history(history: &mut Vec<RigMessage>, max: usize) {
    if history.len() > max {
        let excess = history.len() - max;
        history.drain(0..excess);
    }
    while history
        .first()
        .is_some_and(|message| is_orphan_tool_result(message))
    {
        history.remove(0);
    }
}

pub fn local_compact_summary(messages: &[RigMessage]) -> String {
    let mut lines = vec![format!(
        "Local compact summary of {} earlier message(s):",
        messages.len()
    )];
    for message in messages.iter().take(12) {
        let role = match message {
            RigMessage::User { .. } => "User",
            RigMessage::Assistant { .. } => "Assistant",
            RigMessage::System { .. } => "System",
        };
        lines.push(format!(
            "- {role}: {}",
            truncate_compact_text(&message_text_estimate(message), 200)
        ));
    }
    if messages.len() > 12 {
        lines.push(format!(
            "- ... {} additional compacted message(s)",
            messages.len() - 12
        ));
    }
    lines.join("\n")
}

pub fn truncate_compact_text(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    let mut out = value.chars().take(max_chars).collect::<String>();
    out.push_str("...");
    out
}

/// Rough token estimate: ~4 characters per token for English text. This is a
/// heuristic, not an exact tokenizer count, but good enough for context-window
/// management when a real tokenizer isn't available.
pub fn estimate_tokens(text: &str) -> usize {
    // ceil division by 4
    text.len().div_ceil(4)
}

/// Same byte-based estimate as [`estimate_tokens`], but tagged with its
/// provenance so it can travel alongside a provider-reported usage without
/// being mistaken for truth (B5). Always `UsageSource::ByteEstimated` with
/// `quality < 0.5`. The raw integer hot-path (`estimate_tokens`) is left
/// untouched so existing callers keep their signature.
pub fn estimated_tokens_usage(text: &str) -> UsageEstimate {
    UsageEstimate::byte_estimated(text)
}

/// Extract a best-effort text representation from a rig message for token
/// estimation. Covers user text, assistant text, tool calls, and tool results.
pub fn message_text_estimate(msg: &RigMessage) -> String {
    match msg {
        RigMessage::User { content } => {
            let mut parts = Vec::new();
            for item in content.iter() {
                match item {
                    UserContent::Text(t) => parts.push(t.text.clone()),
                    UserContent::ToolResult(tr) => {
                        for c in tr.content.iter() {
                            if let ToolResultContent::Text(t) = c {
                                parts.push(t.text.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            parts.join(" ")
        }
        RigMessage::Assistant { content, .. } => {
            let mut parts = Vec::new();
            for item in content.iter() {
                match item {
                    AssistantContent::Text(t) => parts.push(t.text.clone()),
                    AssistantContent::ToolCall(tc) => {
                        parts.push(tc.function.name.clone());
                        parts.push(tc.function.arguments.to_string());
                    }
                    _ => {}
                }
            }
            parts.join(" ")
        }
        RigMessage::System { content } => content.clone(),
    }
}

/// Total estimated tokens across all messages in the history.
pub fn total_estimated_tokens(history: &[RigMessage]) -> usize {
    history
        .iter()
        .map(|msg| estimate_tokens(&message_text_estimate(msg)))
        .sum()
}

/// Drop messages from the front until the estimated token count is at or below
/// `max_tokens`. Always keeps the most recent message so the conversation
/// doesn't become empty. After dropping, also removes orphan tool-result
/// leaders (same invariant as `trim_history`).
pub fn trim_history_by_tokens(history: &mut Vec<RigMessage>, max_tokens: usize) {
    if history.len() <= 1 {
        return;
    }
    while total_estimated_tokens(history) > max_tokens && history.len() > 1 {
        history.remove(0);
    }
    while history
        .first()
        .is_some_and(|message| is_orphan_tool_result(message))
    {
        history.remove(0);
    }
}

pub fn compact_history_with_policy(
    history: &mut Vec<RigMessage>,
    max_messages: usize,
    max_tokens: Option<usize>,
) -> Vec<RigMessage> {
    let before = history.clone();
    trim_history(history, max_messages.max(1));
    if let Some(max_tokens) = max_tokens {
        trim_history_by_tokens(history, max_tokens.max(1));
    }
    let dropped = before.len().saturating_sub(history.len());
    before.into_iter().take(dropped).collect()
}
