use std::collections::HashMap;

use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationItemRecord, ConversationStatus,
    ConversationTurnRecord, NoticeLevel, ToolCategory, CONVERSATION_SCHEMA_VERSION,
};
use crate::runtime::run::RunKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TimelineBlockKind {
    Message {
        role: MessageRole,
        text: String,
    },
    Activity {
        items: Vec<ConversationItemRecord>,
    },
    Command {
        command: String,
        output: String,
        exit_code: Option<i64>,
    },
    Workflow {
        name: String,
        output: serde_json::Value,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    TurnError {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TimelineBlock {
    pub(crate) key: String,
    pub(crate) status: ConversationStatus,
    pub(crate) kind: TimelineBlockKind,
}

impl TimelineBlock {
    pub(crate) fn is_operational(&self) -> bool {
        matches!(
            self.kind,
            TimelineBlockKind::Activity { .. }
                | TimelineBlockKind::Command { .. }
                | TimelineBlockKind::Workflow { .. }
        )
    }

    pub(crate) fn is_reasoning_only(&self) -> bool {
        matches!(
            &self.kind,
            TimelineBlockKind::Activity { items }
                if items.iter().all(|item| {
                    matches!(item.content, ConversationItemContent::Reasoning { .. })
                })
        )
    }

    pub(crate) fn is_collapsible(&self) -> bool {
        match &self.kind {
            TimelineBlockKind::Message { .. } | TimelineBlockKind::TurnError { .. } => false,
            TimelineBlockKind::Notice { text, .. } => text.lines().count() > 1,
            TimelineBlockKind::Activity { .. }
            | TimelineBlockKind::Command { .. }
            | TimelineBlockKind::Workflow { .. } => true,
        }
    }

    pub(crate) fn default_expanded(&self, thinking_visible: bool) -> bool {
        match &self.kind {
            TimelineBlockKind::Message { .. } | TimelineBlockKind::TurnError { .. } => true,
            TimelineBlockKind::Command { .. } | TimelineBlockKind::Workflow { .. } => true,
            TimelineBlockKind::Notice { .. } => {
                matches!(
                    self.status,
                    ConversationStatus::Running
                        | ConversationStatus::Failed
                        | ConversationStatus::Cancelled
                        | ConversationStatus::Interrupted
                )
            }
            TimelineBlockKind::Activity { .. } => {
                self.status != ConversationStatus::Completed
                    || (thinking_visible && self.is_reasoning_only())
            }
        }
    }

    pub(crate) fn expanded(
        &self,
        overrides: &HashMap<String, bool>,
        all_operational_expanded: bool,
        thinking_visible: bool,
    ) -> bool {
        overrides.get(&self.key).copied().unwrap_or_else(|| {
            (all_operational_expanded && self.is_operational())
                || self.default_expanded(thinking_visible)
        })
    }

    pub(crate) fn summary(&self) -> String {
        match &self.kind {
            TimelineBlockKind::Message { role, .. } => match role {
                MessageRole::User => "You".to_string(),
                MessageRole::Assistant => "Assistant".to_string(),
            },
            TimelineBlockKind::Activity { items } => activity_summary(items),
            TimelineBlockKind::Command {
                command, exit_code, ..
            } => match exit_code {
                Some(code) => format!("Ran `{command}` · exit {code}"),
                None if self.status == ConversationStatus::Running => {
                    format!("Running `{command}`")
                }
                None => format!("Ran `{command}`"),
            },
            TimelineBlockKind::Workflow { name, .. } => match self.status {
                ConversationStatus::Running => format!("Running workflow `{name}`"),
                ConversationStatus::Completed => format!("Ran workflow `{name}`"),
                ConversationStatus::Failed => format!("Workflow `{name}` failed"),
                ConversationStatus::Cancelled => format!("Workflow `{name}` cancelled"),
                ConversationStatus::Interrupted => format!("Workflow `{name}` interrupted"),
            },
            TimelineBlockKind::Notice { text, .. } => {
                text.lines().next().unwrap_or_default().trim().to_string()
            }
            TimelineBlockKind::TurnError { text } => text.clone(),
        }
    }
}

pub(crate) fn build_timeline(turns: &[ConversationTurnRecord]) -> Vec<TimelineBlock> {
    let mut blocks = Vec::new();
    for turn in turns
        .iter()
        .filter(|turn| turn.disposition == ConversationDisposition::Visible)
    {
        let mut items = turn.items.iter().collect::<Vec<_>>();
        items.sort_by_key(|item| item.sequence);
        let mut activity_group = Vec::new();
        let mut has_failed_item = false;

        for item in items {
            let completed_activity = item.status == ConversationStatus::Completed
                && matches!(
                    item.content,
                    ConversationItemContent::Reasoning { .. }
                        | ConversationItemContent::ToolCall { .. }
                );
            if completed_activity {
                activity_group.push(item.clone());
                continue;
            }

            flush_activity_group(turn, &mut activity_group, &mut blocks);
            has_failed_item |= matches!(
                item.status,
                ConversationStatus::Failed
                    | ConversationStatus::Cancelled
                    | ConversationStatus::Interrupted
            );
            if let Some(block) = item_block(turn, item) {
                blocks.push(block);
            }
        }
        flush_activity_group(turn, &mut activity_group, &mut blocks);

        if let Some(error) = turn
            .error
            .as_ref()
            .filter(|_| !has_failed_item && turn.status != ConversationStatus::Completed)
        {
            blocks.push(TimelineBlock {
                key: format!("turn:{}:error", turn.run_id),
                status: turn.status,
                kind: TimelineBlockKind::TurnError {
                    text: error.clone(),
                },
            });
        }
    }
    blocks
}

pub(crate) fn notice_turn(
    session_id: &str,
    text: impl Into<String>,
    level: NoticeLevel,
) -> ConversationTurnRecord {
    let now = now_u64();
    let run_id = format!("local-{}", uuid::Uuid::new_v4());
    ConversationTurnRecord {
        schema_version: CONVERSATION_SCHEMA_VERSION,
        session_id: session_id.to_string(),
        run_id: run_id.clone(),
        run_kind: RunKind::Task,
        status: ConversationStatus::Completed,
        disposition: ConversationDisposition::Visible,
        started_at_ts: now,
        completed_at_ts: Some(now),
        elapsed_ms: Some(0),
        error: None,
        items: vec![ConversationItemRecord {
            source: None,
            item_id: format!("{run_id}:notice"),
            sequence: 0,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: now,
            completed_at_ts: Some(now),
            content: ConversationItemContent::Notice {
                level,
                text: text.into(),
            },
        }],
    }
}

fn flush_activity_group(
    turn: &ConversationTurnRecord,
    items: &mut Vec<ConversationItemRecord>,
    blocks: &mut Vec<TimelineBlock>,
) {
    if items.is_empty() {
        return;
    }
    let first = &items[0].item_id;
    blocks.push(TimelineBlock {
        key: format!("group:{}:{first}", turn.run_id),
        status: ConversationStatus::Completed,
        kind: TimelineBlockKind::Activity {
            items: std::mem::take(items),
        },
    });
}

fn item_block(
    turn: &ConversationTurnRecord,
    item: &ConversationItemRecord,
) -> Option<TimelineBlock> {
    let kind = match &item.content {
        ConversationItemContent::UserMessage { text, .. } => TimelineBlockKind::Message {
            role: MessageRole::User,
            text: text.clone(),
        },
        ConversationItemContent::AssistantMessage { text } => {
            if text.is_empty() && item.status == ConversationStatus::Completed {
                return None;
            }
            TimelineBlockKind::Message {
                role: MessageRole::Assistant,
                text: text.clone(),
            }
        }
        ConversationItemContent::Reasoning { .. } | ConversationItemContent::ToolCall { .. } => {
            TimelineBlockKind::Activity {
                items: vec![item.clone()],
            }
        }
        ConversationItemContent::Command {
            command,
            output,
            exit_code,
        } => TimelineBlockKind::Command {
            command: command.clone(),
            output: output.clone(),
            exit_code: *exit_code,
        },
        ConversationItemContent::Workflow { name, output } => TimelineBlockKind::Workflow {
            name: name.clone(),
            output: output.clone(),
        },
        ConversationItemContent::Notice { level, text } => TimelineBlockKind::Notice {
            level: *level,
            text: text.clone(),
        },
    };
    let key = if matches!(kind, TimelineBlockKind::Activity { .. }) {
        format!("group:{}:{}", turn.run_id, item.item_id)
    } else {
        format!("item:{}:{}", turn.run_id, item.item_id)
    };
    Some(TimelineBlock {
        key,
        status: item.status,
        kind,
    })
}

fn activity_summary(items: &[ConversationItemRecord]) -> String {
    let mut reasoning_ms = 0_u64;
    let mut categories: HashMap<ToolCategory, usize> = HashMap::new();
    for item in items {
        match &item.content {
            ConversationItemContent::Reasoning { .. } => {
                reasoning_ms = reasoning_ms.saturating_add(
                    item.completed_at_ts
                        .unwrap_or_else(now_u64)
                        .saturating_sub(item.started_at_ts),
                );
            }
            ConversationItemContent::ToolCall { category, .. } => {
                *categories.entry(*category).or_default() += 1;
            }
            _ => {}
        }
    }

    let mut summaries = Vec::new();
    if reasoning_ms > 0
        || items
            .iter()
            .any(|item| matches!(item.content, ConversationItemContent::Reasoning { .. }))
    {
        let seconds = reasoning_ms / 1_000;
        summaries.push(if seconds > 0 {
            format!("Thought for {seconds}s")
        } else {
            "Thought".to_string()
        });
    }
    for category in [
        ToolCategory::Explore,
        ToolCategory::Change,
        ToolCategory::Web,
        ToolCategory::Command,
        ToolCategory::Delegate,
        ToolCategory::Other,
    ] {
        let Some(count) = categories.get(&category).copied() else {
            continue;
        };
        summaries.push(match category {
            ToolCategory::Explore => format!("Explored {count} file{}", plural(count)),
            ToolCategory::Change => format!("Changed {count} file{}", plural(count)),
            ToolCategory::Web if count == 1 => "Searched the web".to_string(),
            ToolCategory::Web => format!("Searched the web {count} times"),
            ToolCategory::Command => format!("Ran {count} command{}", plural(count)),
            ToolCategory::Delegate => format!("Ran {count} subagent{}", plural(count)),
            ToolCategory::Other => format!("Used {count} tool{}", plural(count)),
        });
    }

    if summaries.is_empty() {
        "Activity".to_string()
    } else {
        summaries.join(" · ")
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(
        id: &str,
        sequence: u64,
        status: ConversationStatus,
        content: ConversationItemContent,
    ) -> ConversationItemRecord {
        ConversationItemRecord {
            source: None,
            item_id: id.to_string(),
            sequence,
            revision: 1,
            status,
            started_at_ts: 1_000,
            completed_at_ts: Some(9_000),
            content,
        }
    }

    #[test]
    fn groups_adjacent_completed_activity_and_breaks_on_assistant_text() {
        let mut turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        turn.status = ConversationStatus::Completed;
        turn.items.extend([
            item(
                "reason",
                1,
                ConversationStatus::Completed,
                ConversationItemContent::Reasoning {
                    text: "hmm".to_string(),
                },
            ),
            item(
                "read",
                2,
                ConversationStatus::Completed,
                ConversationItemContent::ToolCall {
                    tool_call_id: "call".to_string(),
                    tool_name: "read".to_string(),
                    category: ToolCategory::Explore,
                    summary: "Read Cargo.toml".to_string(),
                },
            ),
            item(
                "answer",
                3,
                ConversationStatus::Completed,
                ConversationItemContent::AssistantMessage {
                    text: "done".to_string(),
                },
            ),
        ]);

        let blocks = build_timeline(&[turn]);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[1].summary(), "Thought for 8s · Explored 1 file");
        assert!(matches!(
            blocks[2].kind,
            TimelineBlockKind::Message {
                role: MessageRole::Assistant,
                ..
            }
        ));
    }

    #[test]
    fn failed_and_running_activity_stays_expanded() {
        let mut turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        turn.items.push(item(
            "tool",
            1,
            ConversationStatus::Failed,
            ConversationItemContent::ToolCall {
                tool_call_id: "call".to_string(),
                tool_name: "shell".to_string(),
                category: ToolCategory::Command,
                summary: "Shell failed".to_string(),
            },
        ));
        let blocks = build_timeline(&[turn]);
        assert!(blocks[1].default_expanded(false));
    }

    #[test]
    fn activity_key_stays_stable_when_work_completes() {
        let mut turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        turn.items.push(item(
            "tool",
            1,
            ConversationStatus::Running,
            ConversationItemContent::ToolCall {
                tool_call_id: "call".to_string(),
                tool_name: "read".to_string(),
                category: ToolCategory::Explore,
                summary: "Reading Cargo.toml".to_string(),
            },
        ));
        let active_key = build_timeline(&[turn.clone()])[1].key.clone();
        turn.items[1].status = ConversationStatus::Completed;
        let completed_key = build_timeline(&[turn])[1].key.clone();
        assert_eq!(active_key, completed_key);
    }
}
