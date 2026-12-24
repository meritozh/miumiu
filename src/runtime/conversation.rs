use std::collections::HashMap;

use serde_json::Value;

use miumiu_contracts::{agent_event::AgentEvent, llm::TokenUsage};
#[cfg(test)]
use miumiu_core::RunKind;

pub use miumiu_contracts::session::*;

fn append_delta(content: &mut ConversationItemContent, delta: &str) -> bool {
    match content {
        ConversationItemContent::AssistantMessage { text }
        | ConversationItemContent::Reasoning { text } => {
            text.push_str(delta);
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct ConversationProjection {
    turn: ConversationTurnRecord,
}

impl ConversationProjection {
    pub fn new(turn: ConversationTurnRecord) -> Self {
        Self { turn }
    }

    pub fn turn(&self) -> &ConversationTurnRecord {
        &self.turn
    }

    pub fn apply(&mut self, event: &ConversationEvent) -> bool {
        if event.session_id() != self.turn.session_id || event.run_id() != self.turn.run_id {
            return false;
        }
        match event {
            ConversationEvent::TurnStarted { turn, .. } => {
                if turn == &self.turn || turn.items.len() < self.turn.items.len() {
                    return false;
                }
                self.turn = turn.clone();
                true
            }
            ConversationEvent::ItemStarted { item, .. }
            | ConversationEvent::ItemCompleted { item, .. } => {
                if let Some(existing) = self.turn.items.iter_mut().find(|e| e.item_id == item.item_id) {
                    if item.revision <= existing.revision {
                        return false;
                    }
                    *existing = item.clone();
                } else {
                    self.turn.items.push(item.clone());
                    self.turn.items.sort_by_key(|e| e.sequence);
                }
                true
            }
            ConversationEvent::ItemDelta {
                item_id,
                revision,
                delta,
                ..
            } => {
                let Some(item) = self.turn.items.iter_mut().find(|i| i.item_id == *item_id) else {
                    return false;
                };
                if *revision <= item.revision || !append_delta(&mut item.content, delta) {
                    return false;
                }
                item.revision = *revision;
                true
            }
            ConversationEvent::TurnCompleted {
                status,
                completed_at_ts,
                error,
                ..
            } => {
                if self.turn.status == *status
                    && self.turn.completed_at_ts == Some(*completed_at_ts)
                    && self.turn.error == *error
                {
                    return false;
                }
                self.turn.status = *status;
                self.turn.completed_at_ts = Some(*completed_at_ts);
                self.turn.elapsed_ms = Some(completed_at_ts.saturating_sub(self.turn.started_at_ts));
                self.turn.error = error.clone();
                true
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveTool {
    item_id: String,
    arguments: Value,
}

pub struct ConversationProjector {
    projection: ConversationProjection,
    next_sequence: u64,
    event_at_ms: u64,
    active_assistant: Option<String>,
    active_reasoning: Option<String>,
    active_tools: HashMap<String, ActiveTool>,
    source: Option<mmdb::context::RecordPin>,
    message_id: Option<String>,
}

impl ConversationProjector {
    pub fn new(turn: ConversationTurnRecord) -> Self {
        let next_sequence = turn.items.iter().map(|i| i.sequence).max().unwrap_or(0) + 1;
        Self {
            event_at_ms: turn.started_at_ts,
            projection: ConversationProjection::new(turn),
            next_sequence,
            active_assistant: None,
            active_reasoning: None,
            active_tools: HashMap::new(),
            source: None,
            message_id: None,
        }
    }

    pub fn turn(&self) -> &ConversationTurnRecord {
        self.projection.turn()
    }

    pub fn apply_step_input(
        &mut self,
        id: String,
        text: String,
        source: mmdb::context::RecordPin,
        at: u64,
    ) -> Option<ConversationEvent> {
        if self.item(&id).is_some() {
            return None;
        }
        self.source = Some(source);
        self.event_at_ms = at;
        let mut item = self.new_item(
            id,
            ConversationItemContent::UserMessage {
                text,
                attachments: Vec::new(),
            },
        );
        item.status = ConversationStatus::Completed;
        item.completed_at_ts = Some(at);
        let event = ConversationEvent::ItemCompleted {
            session_id: self.turn().session_id.clone(),
            run_id: self.turn().run_id.clone(),
            item,
        };
        self.projection.apply(&event);
        Some(event)
    }

    pub fn apply_saved_event_at(
        &mut self,
        event: AgentEvent,
        source: mmdb::context::RecordPin,
        message_id: Option<String>,
        occurred_at_ms: u64,
    ) -> Vec<ConversationEvent> {
        self.source = Some(source);
        if matches!(event, AgentEvent::TurnStart { .. }) {
            self.message_id = message_id;
        }
        self.apply_event_at(event, occurred_at_ms)
    }

    pub fn apply_agent_event(&mut self, event: AgentEvent) -> Vec<ConversationEvent> {
        self.apply_event_at(event, now_u64())
    }

    fn apply_event_at(&mut self, event: AgentEvent, occurred_at_ms: u64) -> Vec<ConversationEvent> {
        self.event_at_ms = occurred_at_ms;
        let mut events = Vec::new();
        match event {
            // Approvals reach a session's streams from the attempt ledger;
            // the turn's conversation does not show them.
            AgentEvent::HarnessDraft { .. }
            | AgentEvent::ApprovalRequested { .. }
            | AgentEvent::ApprovalResolved { .. } => {}
            AgentEvent::TextDelta { delta } => {
                self.finish_stream(false, ConversationStatus::Completed, &mut events);
                let item_id = self.ensure_stream(true, &mut events);
                self.push_delta(&item_id, delta, &mut events);
            }
            AgentEvent::Reasoning { delta } => {
                self.finish_stream(true, ConversationStatus::Completed, &mut events);
                let item_id = self.ensure_stream(false, &mut events);
                self.push_delta(&item_id, delta, &mut events);
            }
            AgentEvent::TurnStart { .. } | AgentEvent::Progress { .. } => {
                self.finish_streams(ConversationStatus::Completed, &mut events);
            }
            AgentEvent::ToolStart {
                tool_name,
                tool_call_id,
                arguments,
                ..
            } => {
                self.finish_streams(ConversationStatus::Completed, &mut events);
                let item_id =
                    self.start_tool_item(&tool_call_id, &tool_name, &arguments, &mut events);
                self.active_tools
                    .insert(tool_call_id, ActiveTool { item_id, arguments });
            }
            AgentEvent::ToolEnd {
                tool_name,
                tool_call_id,
                result,
                outcome,
                error,
                ..
            } => {
                let success = outcome.is_success();
                let active = self.active_tools.remove(&tool_call_id);
                let arguments = active
                    .as_ref()
                    .map(|tool| tool.arguments.clone())
                    .unwrap_or(Value::Null);
                let item_id = active
                    .map(|tool| tool.item_id)
                    .unwrap_or_else(|| format!("tool:{tool_call_id}"));
                if self.item(&item_id).is_none() {
                    self.start_tool_item(&tool_call_id, &tool_name, &arguments, &mut events);
                }
                let parsed_result = serde_json::from_str::<Value>(&result).ok();
                let (category, summary) = tool_summary(
                    &tool_name,
                    &arguments,
                    parsed_result.as_ref(),
                    success,
                    error.as_deref(),
                );
                if let Some(mut item) = self.item(&item_id).cloned() {
                    item.revision += 1;
                    item.status = if success {
                        ConversationStatus::Completed
                    } else {
                        ConversationStatus::Failed
                    };
                    item.completed_at_ts = Some(self.event_at_ms);
                    item.content = ConversationItemContent::ToolCall {
                        tool_call_id,
                        tool_name,
                        category,
                        summary,
                    };
                    self.emit_item_completed(item, &mut events);
                }
            }
            AgentEvent::Done { usage, .. } => {
                self.finish_streams(ConversationStatus::Completed, &mut events);
                self.finish_turn(ConversationStatus::Completed, None, usage, &mut events);
            }
            AgentEvent::Error { message } => {
                self.finish_all(ConversationStatus::Failed, &mut events);
                self.finish_turn(ConversationStatus::Failed, Some(message), None, &mut events);
            }
        }
        events
    }

    pub fn settle_draft(
        &mut self,
        status: ConversationStatus,
        source: mmdb::context::RecordPin,
        at: u64,
    ) -> Vec<ConversationEvent> {
        self.source = Some(source.clone());
        self.event_at_ms = at;
        let mut updates = Vec::new();
        for item_id in [self.active_assistant.take(), self.active_reasoning.take()]
            .into_iter()
            .flatten()
        {
            if let Some(mut item) = self.item(&item_id).cloned() {
                item.source = Some(source.clone());
                item.status = status;
                item.completed_at_ts = Some(at);
                item.revision += 1;
                self.emit_item_completed(item, &mut updates);
            }
        }
        updates
    }

    pub fn interrupt(&mut self, error: impl Into<String>) -> Vec<ConversationEvent> {
        self.event_at_ms = now_u64();
        let mut events = Vec::new();
        self.finish_all(ConversationStatus::Interrupted, &mut events);
        self.finish_turn(
            ConversationStatus::Interrupted,
            Some(error.into()),
            None,
            &mut events,
        );
        events
    }

    fn ensure_stream(
        &mut self,
        is_assistant: bool,
        events: &mut Vec<ConversationEvent>,
    ) -> String {
        let existing = if is_assistant {
            &mut self.active_assistant
        } else {
            &mut self.active_reasoning
        };
        if let Some(item_id) = existing {
            return item_id.clone();
        }
        let item_id = format!(
            "{}:{}",
            self.message_id.as_deref().unwrap_or(&self.turn().run_id),
            self.next_sequence
        );
        let content = if is_assistant {
            ConversationItemContent::AssistantMessage {
                text: String::new(),
            }
        } else {
            ConversationItemContent::Reasoning {
                text: String::new(),
            }
        };
        let item = self.new_item(item_id.clone(), content);
        if is_assistant {
            self.active_assistant = Some(item_id.clone());
        } else {
            self.active_reasoning = Some(item_id.clone());
        }
        self.emit(
            ConversationEvent::ItemStarted {
                session_id: self.turn().session_id.clone(),
                run_id: self.turn().run_id.clone(),
                item,
            },
            events,
        );
        item_id
    }

    fn start_tool_item(
        &mut self,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
        events: &mut Vec<ConversationEvent>,
    ) -> String {
        let (category, summary) = tool_summary(tool_name, arguments, None, true, None);
        let item_id = format!("tool:{tool_call_id}");
        let item = self.new_item(
            item_id.clone(),
            ConversationItemContent::ToolCall {
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                category,
                summary,
            },
        );
        self.emit(
            ConversationEvent::ItemStarted {
                session_id: self.turn().session_id.clone(),
                run_id: self.turn().run_id.clone(),
                item,
            },
            events,
        );
        item_id
    }

    fn finish_stream(
        &mut self,
        is_assistant: bool,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        let slot = if is_assistant {
            &mut self.active_assistant
        } else {
            &mut self.active_reasoning
        };
        if let Some(item_id) = slot.take() {
            self.complete_item(&item_id, status, events);
        }
    }

    fn finish_streams(
        &mut self,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        self.finish_stream(true, status, events);
        self.finish_stream(false, status, events);
    }

    fn finish_all(&mut self, status: ConversationStatus, events: &mut Vec<ConversationEvent>) {
        self.finish_streams(status, events);
        let item_ids: Vec<_> = self.active_tools.drain().map(|(_, t)| t.item_id).collect();
        for item_id in item_ids {
            self.complete_item(&item_id, status, events);
        }
    }

    fn complete_item(
        &mut self,
        item_id: &str,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        let Some(mut item) = self.item(item_id).cloned() else {
            return;
        };
        item.revision += 1;
        item.status = status;
        item.completed_at_ts = Some(self.event_at_ms);
        self.emit_item_completed(item, events);
    }

    fn emit_item_completed(
        &mut self,
        item: ConversationItemRecord,
        events: &mut Vec<ConversationEvent>,
    ) {
        self.emit(
            ConversationEvent::ItemCompleted {
                session_id: self.turn().session_id.clone(),
                run_id: self.turn().run_id.clone(),
                item,
            },
            events,
        );
    }

    fn finish_turn(
        &mut self,
        status: ConversationStatus,
        error: Option<String>,
        usage: Option<TokenUsage>,
        events: &mut Vec<ConversationEvent>,
    ) {
        self.emit(
            ConversationEvent::TurnCompleted {
                session_id: self.turn().session_id.clone(),
                run_id: self.turn().run_id.clone(),
                status,
                completed_at_ts: self.event_at_ms,
                error,
                usage,
            },
            events,
        );
    }

    fn push_delta(&mut self, item_id: &str, delta: String, events: &mut Vec<ConversationEvent>) {
        let revision = self.item(item_id).map_or(1, |item| item.revision + 1);
        self.emit(
            ConversationEvent::ItemDelta {
                session_id: self.turn().session_id.clone(),
                run_id: self.turn().run_id.clone(),
                item_id: item_id.to_string(),
                revision,
                delta,
            },
            events,
        );
    }

    fn emit(&mut self, event: ConversationEvent, events: &mut Vec<ConversationEvent>) {
        self.projection.apply(&event);
        events.push(event);
    }

    fn item(&self, item_id: &str) -> Option<&ConversationItemRecord> {
        self.turn().items.iter().find(|item| item.item_id == item_id)
    }

    fn new_item(
        &mut self,
        item_id: String,
        content: ConversationItemContent,
    ) -> ConversationItemRecord {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        ConversationItemRecord {
            source: self.source.clone(),
            item_id,
            sequence,
            revision: 1,
            status: ConversationStatus::Running,
            started_at_ts: self.event_at_ms,
            completed_at_ts: None,
            content,
        }
    }
}

/// Ends a turn's view with its final status. Items still running end with the
/// turn; a cancellation also takes over items that stopped failed or interrupted
/// on the way. Live delivery and every later read finish a turn this way.
pub fn finish_turn(
    turn: &mut ConversationTurnRecord,
    status: ConversationStatus,
    completed_at_ts: u64,
    error: Option<String>,
) {
    turn.status = status;
    turn.completed_at_ts = Some(completed_at_ts);
    turn.elapsed_ms = Some(completed_at_ts.saturating_sub(turn.started_at_ts));
    turn.error = error;
    for item in &mut turn.items {
        let finalize = item.status == ConversationStatus::Running
            || (status == ConversationStatus::Cancelled
                && matches!(item.status, ConversationStatus::Failed | ConversationStatus::Interrupted));
        if finalize {
            item.status = status;
            item.completed_at_ts = Some(completed_at_ts);
            item.revision = item.revision.saturating_add(1);
        }
    }
}

pub fn tool_summary(
    tool_name: &str,
    arguments: &Value,
    result: Option<&Value>,
    success: bool,
    error: Option<&str>,
) -> (ToolCategory, String) {
    let category = match tool_name {
        "read" | "glob" | "grep" => ToolCategory::Explore,
        "write" | "edit" => ToolCategory::Change,
        "web_search" | "web_fetch" => ToolCategory::Web,
        "shell" => ToolCategory::Command,
        "delegate" => ToolCategory::Delegate,
        _ => ToolCategory::Other,
    };
    let action = match tool_name {
        "read" => format!("Read {}", value_text(arguments, "path", "file")),
        "write" => format!("Wrote {}", value_text(arguments, "path", "file")),
        "edit" => format!("Edited {}", value_text(arguments, "path", "file")),
        "glob" => format!("Matched {}", value_text(arguments, "pattern", "files")),
        "grep" => format!("Searched for {}", value_text(arguments, "pattern", "content")),
        "shell" => format!("Ran {}", truncate(&value_text(arguments, "command", "command"), 96)),
        "web_search" => format!("Searched the web for {}", truncate(&value_text(arguments, "query", "query"), 80)),
        "web_fetch" => format!("Read {}", truncate(&value_text(arguments, "url", "page"), 96)),
        "delegate" => format!("Delegated {}", truncate(&value_text(arguments, "task", "a task"), 64)),
        _ => format!("Used {tool_name}"),
    };
    if !success {
        let suffix = error
            .filter(|e| !e.trim().is_empty())
            .map(|e| format!(": {}", truncate(e, 80)))
            .unwrap_or_default();
        return (category, format!("{action} failed{suffix}"));
    }

    let detail = result.and_then(|value| match tool_name {
        "read" => value["file_size_bytes"].as_u64().map(|b| format!("{b} bytes")),
        "glob" => value["files"].as_array().map(|f| format!("{} files", f.len())),
        "grep" => value["matches"].as_array().map(|m| format!("{} matches", m.len())),
        "shell" => match (
            value["exit_code"].as_i64().map(|c| format!("exit {c}")),
            value["duration_ms"].as_u64().map(format_duration_ms),
        ) {
            (Some(e), Some(d)) => Some(format!("{e}, {d}")),
            (Some(e), None) => Some(e),
            (None, Some(d)) => Some(d),
            (None, None) => None,
        },
        "web_search" => value["results"].as_array().map(|r| format!("{} results", r.len())),
        "web_fetch" => match (value["status"].as_u64(), value["content"].as_str().map(str::len)) {
            (Some(s), Some(b)) => Some(format!("HTTP {s}, {b} bytes")),
            (Some(s), None) => Some(format!("HTTP {s}")),
            (None, Some(b)) => Some(format!("{b} bytes")),
            (None, None) => None,
        },
        _ => None,
    });
    (category, detail.map_or(action.clone(), |d| format!("{action} ({d})")))
}

fn value_text(value: &Value, key: &str, fallback: &str) -> String {
    value[key]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .unwrap_or(fallback)
        .to_string()
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::StopReason;
    use miumiu_core::tool::{ToolEffectContract, ToolOutcome};

    fn projector() -> ConversationProjector {
        ConversationProjector::new(ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello"))
    }

    #[test]
    fn projection_deduplicates_deltas_and_boundary_events() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut projection = ConversationProjection::new(turn.clone());
        assert!(!projection.apply(&ConversationEvent::TurnStarted { session_id: "session".into(), run_id: "run".into(), turn }));
        let item = ConversationItemRecord {
            source: None,
            item_id: "answer".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Running,
            started_at_ts: 1,
            completed_at_ts: None,
            content: ConversationItemContent::AssistantMessage { text: String::new() },
        };
        projection.apply(&ConversationEvent::ItemStarted { session_id: "session".into(), run_id: "run".into(), item });
        let delta = ConversationEvent::ItemDelta { session_id: "session".into(), run_id: "run".into(), item_id: "answer".into(), revision: 2, delta: "hi".into() };
        assert!(projection.apply(&delta) && !projection.apply(&delta));
        assert_eq!(projection.turn().items[1].content, ConversationItemContent::AssistantMessage { text: "hi".into() });
        let completed = ConversationEvent::TurnCompleted { session_id: "session".into(), run_id: "run".into(), status: ConversationStatus::Completed, completed_at_ts: 2, error: None, usage: None };
        assert!(projection.apply(&completed) && !projection.apply(&completed));
        assert_eq!(serde_json::to_value(ConversationStatus::Cancelled).unwrap(), serde_json::json!("cancelled"));
    }

    #[test]
    fn projector_tracks_cycles_tools_and_orphans() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::Reasoning { delta: "first thought".into() });
        projector.apply_agent_event(AgentEvent::TextDelta { delta: "first answer".into() });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 2 });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            arguments: serde_json::json!({"path": "one"}),
            effect_contract: ToolEffectContract::read_only(),
        });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            arguments: serde_json::json!({"pattern": "two"}),
            effect_contract: ToolEffectContract::read_only(),
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            result: serde_json::json!({"matches": []}).to_string(),
            success: true,
            outcome: ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            result: serde_json::json!({"file_size_bytes": 42}).to_string(),
            success: true,
            outcome: ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "mcp.weather".into(),
            tool_call_id: "orphan".into(),
            result: "{}".into(),
            success: false,
            outcome: ToolOutcome::FailedNoEffect,
            error: Some("offline".into()),
        });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 3 });
        projector.apply_agent_event(AgentEvent::TextDelta { delta: "final answer".into() });
        projector.apply_agent_event(AgentEvent::Done { stop_reason: StopReason::Stop, usage: Some(TokenUsage::default()) });

        let turn = projector.turn();
        assert_eq!(turn.status, ConversationStatus::Completed);
        assert!(turn.items.windows(2).all(|items| items[0].sequence < items[1].sequence));
        assert_eq!(turn.items.iter().filter(|i| matches!(i.content, ConversationItemContent::AssistantMessage { .. })).count(), 2);
        assert!(turn.items.iter().any(|i| matches!(&i.content, ConversationItemContent::ToolCall { tool_call_id, summary, .. } if tool_call_id == "call-1" && summary.contains("42 bytes"))));
        assert!(turn.items.iter().any(|i| i.item_id == "tool:orphan" && i.status == ConversationStatus::Failed));
    }

    #[test]
    fn failure_and_interrupt_finalize_active_items() {
        let mut failed = projector();
        failed.apply_agent_event(AgentEvent::Reasoning { delta: "thinking".into() });
        failed.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "shell".into(),
            tool_call_id: "call".into(),
            arguments: serde_json::json!({"command": "false"}),
            effect_contract: ToolEffectContract::non_idempotent_write(),
        });
        failed.apply_agent_event(AgentEvent::Error { message: "provider failed".into() });
        assert_eq!(failed.turn().status, ConversationStatus::Failed);
        assert!(failed.turn().items.iter().all(|i| i.sequence == 0 || i.status != ConversationStatus::Running));

        let mut interrupted = projector();
        interrupted.apply_agent_event(AgentEvent::TextDelta { delta: "partial".into() });
        let events = interrupted.interrupt("cancelled");
        assert!(matches!(events.last(), Some(ConversationEvent::TurnCompleted { status: ConversationStatus::Interrupted, .. })));
        assert_eq!(interrupted.turn().items[1].status, ConversationStatus::Interrupted);
    }

    #[test]
    fn delegate_summary_names_the_task() {
        let summary = |arguments: Value| tool_summary("delegate", &arguments, None, true, None);
        assert_eq!(summary(serde_json::json!({"task": "look it up", "plan": true})), (ToolCategory::Delegate, "Delegated look it up".to_string()));
        let long = "x".repeat(70);
        assert_eq!(summary(serde_json::json!({"task": long})).1, format!("Delegated {}...", "x".repeat(64)));
        assert_eq!(summary(serde_json::json!({"task": " "})).1, "Delegated a task");
        let result = serde_json::json!({"status": "completed", "output": "done", "childSession": "c", "childRunId": "r"});
        let (_, ended) = tool_summary("delegate", &serde_json::json!({"task": "look it up"}), Some(&result), true, None);
        assert_eq!(ended, "Delegated look it up");
    }
}
