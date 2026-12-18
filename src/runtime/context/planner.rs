//! 5-layer asymmetric model window planner for multi-topic sessions.
//!
//! Window layers (assembled in fixed order):
//! 1. Static `System` prompt (owned by `PromptRuntime`, untouched here).
//! 2. Focal topic history (valid `TopicCheckpoint` + post-compaction focal turns &
//!    bounded tool outputs) plus read-only summaries for cross-referenced or
//!    ambiguous sibling topics (never expanding non-focal tool payloads).
//! 3. Cross-topic `Fresh Tail`: up to 6 recent non-focal human/assistant text
//!    exchanges labeled `[topic:<id> <title>]`, strictly stripped of tool calls/results
//!    and bounded to 4096 bytes.
//! 4. `Ephemeral` dynamic prefixes (`Active Topics Board` <= 2048 bytes, focal
//!    topic project instructions + workspace hint, scoped memory recall <= 8 KiB).
//! 5. Current user input.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use miumiu_contracts::context::TopicCheckpoint;
use miumiu_contracts::model::ModelMessage;
use miumiu_contracts::topic::{TopicRecord, TopicRouteDecision, TopicRouteKind};
use miumiu_core::{TopicId, WorkId};
use mmdb::context::{ContextError, RecordBody};
use mmdb::Actor;

use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationTurnRecord,
};
use crate::runtime::run::{RunContext, RunKind};
use crate::runtime::topic::{
    render_active_topics_board, truncate_utf8_bytes, MAX_ACTIVE_TOPICS_BOARD_BYTES,
};

use super::recovery::MAX_RESTORE_BYTES;
use super::ContextCoordinator;

pub const FRESH_TAIL_MAX_TURNS: usize = 6;
pub const FRESH_TAIL_MAX_BYTES: usize = 4096;
pub const REFERENCED_TOPIC_MAX_BYTES: usize = 1024;

/// Pure builder for Layer 3 cross-topic Fresh Tail messages.
/// Takes visible foreground turns, inspects the last `max_turns` turns in the
/// session, keeps only non-focal turns, strips all tool/command/reasoning items,
/// prefixes with `[topic:<id> <title>]`, and enforces `max_bytes`.
pub(crate) fn build_fresh_tail_messages(
    turns: &[ConversationTurnRecord],
    focus_topic_id: TopicId,
    topic_titles: &HashMap<TopicId, String>,
    max_turns: usize,
    max_bytes: usize,
) -> Vec<ModelMessage> {
    if max_turns == 0 || max_bytes == 0 {
        return Vec::new();
    }
    let recent_visible: Vec<&ConversationTurnRecord> = turns
        .iter()
        .filter(|t| {
            t.disposition == ConversationDisposition::Visible && t.run_kind == RunKind::Chat
        })
        .rev()
        .take(max_turns)
        .collect();

    let mut selected_pairs: Vec<Vec<ModelMessage>> = Vec::new();
    let mut used_bytes = 0usize;

    // Iterate newest-first so most recent cross-topic context wins budget.
    for turn in recent_visible {
        if turn.topic_id == Some(focus_topic_id) {
            continue;
        }
        let (user_text, assistant_text) = extract_plain_exchange(turn);
        if user_text.is_empty() && assistant_text.is_empty() {
            continue;
        }
        let prefix = format_topic_tag(turn.topic_id, topic_titles);
        let mut pair = Vec::new();
        let mut pair_bytes = 0usize;

        if !user_text.is_empty() {
            let line = format!("{prefix} {}", collapse_inline(&user_text, 512));
            pair_bytes += line.len();
            pair.push(ModelMessage::user(line));
        }
        if !assistant_text.is_empty() {
            let line = format!("{prefix} {}", collapse_inline(&assistant_text, 512));
            pair_bytes += line.len();
            pair.push(ModelMessage::assistant(line));
        }

        if pair.is_empty() || used_bytes.saturating_add(pair_bytes) > max_bytes {
            continue;
        }
        used_bytes += pair_bytes;
        selected_pairs.push(pair);
    }

    selected_pairs.reverse();
    selected_pairs.into_iter().flatten().collect()
}

/// Pure builder for Layer 4 `Ephemeral` Active Topics Board.
pub(crate) fn build_active_topics_board_prefix(
    topics: &[TopicRecord],
    focus_topic_id: TopicId,
    presented_works: &HashMap<WorkId, String>,
) -> Option<String> {
    render_active_topics_board(
        topics,
        focus_topic_id,
        presented_works,
        MAX_ACTIVE_TOPICS_BOARD_BYTES,
    )
}

fn extract_plain_exchange(turn: &ConversationTurnRecord) -> (String, String) {
    let mut user = String::new();
    let mut assistant = String::new();
    for item in &turn.items {
        match &item.content {
            ConversationItemContent::UserMessage { text, .. } if user.is_empty() => {
                user = text.trim().to_string();
            }
            ConversationItemContent::AssistantMessage { text } if !text.trim().is_empty() => {
                assistant = text.trim().to_string();
            }
            // Strictly exclude ToolCall, Command, Workflow, Reasoning, Notice payloads.
            _ => {}
        }
    }
    (user, assistant)
}

fn format_topic_tag(topic_id: Option<TopicId>, titles: &HashMap<TopicId, String>) -> String {
    match topic_id {
        Some(id) => {
            let title = titles
                .get(&id)
                .map(|t| collapse_inline(t, 48))
                .unwrap_or_else(|| "Topic".to_string());
            format!("[topic:{id} {title}]")
        }
        None => "[topic:unassigned]".to_string(),
    }
}

fn collapse_inline(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8_bytes(&collapsed, max_bytes).to_string()
}

impl ContextCoordinator {
    /// Restores the asymmetric 5-layer model history (Layers 2 + 3) for a turn
    /// at a stable MMDB availability epoch. Falls back to legacy session/run
    /// restoration when `run.topic_id` is `None` or for child runs.
    pub(crate) async fn restore_turn_window_with_topic(
        &self,
        run: &RunContext,
        decision: Option<&TopicRouteDecision>,
    ) -> Result<(Vec<ModelMessage>, u64)> {
        if run.parent_run_id.is_some() || run.topic_id.is_none() {
            return self.restore_turn_window_at_epoch(run).await;
        }
        let focus_topic_id = run.topic_id.expect("checked above");
        for _ in 0..3 {
            let epoch = self.availability_epoch().await?;
            let messages = self
                .build_asymmetric_topic_history(&run.session_id, focus_topic_id, decision)
                .await?;
            if self.availability_epoch().await? == epoch {
                return Ok((messages, epoch));
            }
        }
        anyhow::bail!("context changed repeatedly during topic window recovery; retry after it settles")
    }

    async fn build_asymmetric_topic_history(
        &self,
        session: &str,
        focus_topic_id: TopicId,
        decision: Option<&TopicRouteDecision>,
    ) -> Result<Vec<ModelMessage>> {
        // Layer 2a: Focal topic checkpoint + post-compaction focal history.
        let mut messages = self
            .restore_available_window(session, MAX_RESTORE_BYTES, None, None, Some(focus_topic_id))
            .await?;

        let (topic_titles, topic_records) = self
            .topics()
            .and_then(|reg| reg.list_topics(session).ok())
            .map(|snap| {
                let titles: HashMap<TopicId, String> = snap
                    .topics
                    .iter()
                    .map(|t| (t.topic_id, t.title.clone()))
                    .collect();
                (titles, snap.topics)
            })
            .unwrap_or_default();

        // Layer 2b: Read-only summaries for referenced or ambiguous sibling topics.
        let mut referenced_ids: Vec<TopicId> = Vec::new();
        let mut seen = HashSet::from([focus_topic_id]);
        if let Some(d) = decision {
            for id in &d.referenced_topic_ids {
                if seen.insert(*id) {
                    referenced_ids.push(*id);
                }
            }
            if let TopicRouteKind::Ambiguous { candidates } = &d.kind {
                for id in candidates {
                    if seen.insert(*id) {
                        referenced_ids.push(*id);
                    }
                }
            }
        }

        let turns = self.conversation(session).await.unwrap_or_default();
        for ref_id in &referenced_ids {
            if let Some(card) = self
                .render_referenced_topic_summary(session, *ref_id, &topic_titles, &turns)
                .await?
            {
                messages.push(ModelMessage::user(card));
            }
        }

        if let Some(TopicRouteDecision {
            kind: TopicRouteKind::Ambiguous { candidates },
            ..
        }) = decision
        {
            let labels: Vec<String> = candidates
                .iter()
                .map(|id| {
                    let title = topic_titles
                        .get(id)
                        .cloned()
                        .unwrap_or_else(|| id.to_string());
                    let pending = topic_records
                        .iter()
                        .find(|t| t.topic_id == *id)
                        .and_then(|t| t.pending_attention.as_ref())
                        .map(|a| format!(" (pending: {})", collapse_inline(&a.prompt, 80)))
                        .unwrap_or_default();
                    format!("- {id}: \"{title}\"{pending}")
                })
                .collect();
            messages.push(ModelMessage::user(format!(
                "[Topic Ambiguity Notice]\nThe user's short message could refer to multiple awaiting topics:\n{}\nAsk the user to clarify which topic they mean before taking action or modifying work.",
                labels.join("\n")
            )));
        }

        // Layer 3: Cross-topic Fresh Tail (<= 6 recent non-focal plain text turns, <= 4096 bytes).
        let tail = build_fresh_tail_messages(
            &turns,
            focus_topic_id,
            &topic_titles,
            FRESH_TAIL_MAX_TURNS,
            FRESH_TAIL_MAX_BYTES,
        );
        messages.extend(tail);

        Ok(messages)
    }

    async fn render_referenced_topic_summary(
        &self,
        session: &str,
        topic_id: TopicId,
        titles: &HashMap<TopicId, String>,
        turns: &[ConversationTurnRecord],
    ) -> Result<Option<String>> {
        let title = titles
            .get(&topic_id)
            .cloned()
            .unwrap_or_else(|| "Topic".to_string());
        let session_owned = session.to_string();
        let tid_str = topic_id.to_string();
        let access = self.access(None, Actor::System);
        let cp_record = self
            .call(access, move |store| {
                let Some(header) = store.latest_topic_checkpoint(&session_owned, &tid_str)? else {
                    return Ok(None);
                };
                match store
                    .validate_current(std::slice::from_ref(&header.pin), None)
                    .and_then(|()| store.read(&header.pin))
                {
                    Ok(record) => Ok(Some(record)),
                    Err(ContextError::Unavailable(_) | ContextError::Expired(_)) => Ok(None),
                    Err(error) => Err(error),
                }
            })
            .await?;

        if let Some(record) = cp_record {
            if let RecordBody::Checkpoint(val) = record.body {
                let body = if let Ok(cp) = serde_json::from_value::<TopicCheckpoint>(val.clone()) {
                    let mut text = format!(
                        "[Referenced Topic Context — read-only, no tool payloads]\ntopic_id={topic_id} title=\"{}\"\ngoal: {}\nnext_step: {}",
                        collapse_inline(&cp.title, 64),
                        collapse_inline(&cp.goal, 200),
                        collapse_inline(&cp.next_step, 160),
                    );
                    if !cp.decisions_and_constraints.is_empty() {
                        text.push_str(&format!(
                            "\ndecisions: {}",
                            collapse_inline(&cp.decisions_and_constraints.join("; "), 240)
                        ));
                    }
                    if let Some(q) = &cp.open_question {
                        text.push_str(&format!("\nopen_question: {}", collapse_inline(q, 160)));
                    }
                    text
                } else {
                    format!(
                        "[Referenced Topic Context — read-only]\ntopic_id={topic_id} title=\"{}\"\ncheckpoint: {}",
                        collapse_inline(&title, 64),
                        collapse_inline(&val.to_string(), 600)
                    )
                };
                return Ok(Some(
                    truncate_utf8_bytes(&body, REFERENCED_TOPIC_MAX_BYTES).to_string(),
                ));
            }
        }

        // Fallback to latest visible turn conclusion excerpt (no tool payloads).
        let latest = turns.iter().rev().find(|t| {
            t.disposition == ConversationDisposition::Visible
                && t.run_kind == RunKind::Chat
                && t.topic_id == Some(topic_id)
        });
        let Some(turn) = latest else {
            return Ok(None);
        };
        let (user, assistant) = extract_plain_exchange(turn);
        if user.is_empty() && assistant.is_empty() {
            return Ok(None);
        }
        let body = format!(
            "[Referenced Topic Context — read-only, no tool payloads]\ntopic_id={topic_id} title=\"{}\"\nlast_user: {}\nlast_assistant: {}",
            collapse_inline(&title, 64),
            collapse_inline(&user, 280),
            collapse_inline(&assistant, 400),
        );
        Ok(Some(
            truncate_utf8_bytes(&body, REFERENCED_TOPIC_MAX_BYTES).to_string(),
        ))
    }

    /// Renders Layer 4 `Ephemeral` Active Topics Board for the foreground turn.
    pub(crate) fn render_ephemeral_topics_board(
        &self,
        session: &str,
        focus_topic_id: TopicId,
        presented_works: &HashMap<WorkId, String>,
    ) -> Option<String> {
        let topics = self.topics()?.list_topics(session).ok()?.topics;
        build_active_topics_board_prefix(&topics, focus_topic_id, presented_works)
    }
}
