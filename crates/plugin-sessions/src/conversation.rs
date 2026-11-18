use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use miumiu_contracts::{agent_event::AgentEvent, llm::TokenUsage};
use miumiu_core::RunKind;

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItemContent {
    UserMessage {
        text: String,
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

impl ConversationItemContent {
    fn append_delta(&mut self, delta: &str) -> bool {
        match self {
            Self::AssistantMessage { text } | Self::Reasoning { text } => {
                text.push_str(delta);
                true
            }
            _ => false,
        }
    }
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
    pub error: Option<String>,
    pub items: Vec<ConversationItemRecord>,
}

impl ConversationTurnRecord {
    pub fn for_execution(input: &plugin_runs::ExecutionInput) -> anyhow::Result<Self> {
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
        Self::new_at(session_id, run_id, run_kind, user_text, now_u64())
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
                },
            }],
        }
    }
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
                if turn == &self.turn {
                    false
                } else if turn.items.len() >= self.turn.items.len() {
                    self.turn = turn.clone();
                    true
                } else {
                    false
                }
            }
            ConversationEvent::ItemStarted { item, .. }
            | ConversationEvent::ItemCompleted { item, .. } => self.upsert_item(item),
            ConversationEvent::ItemDelta {
                item_id,
                revision,
                delta,
                ..
            } => {
                let Some(item) = self
                    .turn
                    .items
                    .iter_mut()
                    .find(|item| item.item_id == *item_id)
                else {
                    return false;
                };
                if *revision <= item.revision || !item.content.append_delta(delta) {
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
                self.turn.error = error.clone();
                true
            }
        }
    }

    fn upsert_item(&mut self, item: &ConversationItemRecord) -> bool {
        if let Some(existing) = self
            .turn
            .items
            .iter_mut()
            .find(|existing| existing.item_id == item.item_id)
        {
            if item.revision <= existing.revision {
                return false;
            }
            *existing = item.clone();
        } else {
            self.turn.items.push(item.clone());
            self.turn.items.sort_by_key(|item| item.sequence);
        }
        true
    }
}

#[derive(Debug, Clone)]
struct ActiveItem {
    item_id: String,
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
    active_assistant: Option<ActiveItem>,
    active_reasoning: Option<ActiveItem>,
    active_tools: HashMap<String, ActiveTool>,
    source: Option<mmdb::context::RecordPin>,
    message_id: Option<String>,
}

impl ConversationProjector {
    pub fn new(turn: ConversationTurnRecord) -> Self {
        let next_sequence = turn
            .items
            .iter()
            .map(|item| item.sequence)
            .max()
            .unwrap_or(0)
            + 1;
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

    /// A queued human input can join an existing turn at a native step.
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
        let mut item = self.new_item(id, ConversationItemContent::UserMessage { text });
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

    pub fn apply_saved_event(
        &mut self,
        event: AgentEvent,
        source: mmdb::context::RecordPin,
        message_id: Option<String>,
    ) -> Vec<ConversationEvent> {
        self.apply_saved_event_at(event, source, message_id, now_u64())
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
            AgentEvent::HarnessDraft { .. } => {}
            AgentEvent::TextDelta { delta } => {
                self.finish_reasoning(ConversationStatus::Completed, &mut events);
                let item_id = self.ensure_assistant(&mut events);
                self.push_delta(&item_id, delta, &mut events);
            }
            AgentEvent::Reasoning { delta } => {
                self.finish_assistant(ConversationStatus::Completed, &mut events);
                let item_id = self.ensure_reasoning(&mut events);
                self.push_delta(&item_id, delta, &mut events);
            }
            AgentEvent::TurnStart { .. } | AgentEvent::Progress { .. } => {
                self.finish_assistant(ConversationStatus::Completed, &mut events);
                self.finish_reasoning(ConversationStatus::Completed, &mut events);
            }
            AgentEvent::ToolStart {
                tool_name,
                tool_call_id,
                arguments,
                ..
            } => {
                self.finish_assistant(ConversationStatus::Completed, &mut events);
                self.finish_reasoning(ConversationStatus::Completed, &mut events);
                let (category, summary) = tool_summary(&tool_name, &arguments, None, true, None);
                let item_id = format!("tool:{tool_call_id}");
                let item = self.new_item(
                    item_id.clone(),
                    ConversationItemContent::ToolCall {
                        tool_call_id: tool_call_id.clone(),
                        tool_name,
                        category,
                        summary,
                    },
                );
                self.active_tools
                    .insert(tool_call_id, ActiveTool { item_id, arguments });
                self.emit(
                    ConversationEvent::ItemStarted {
                        session_id: self.turn().session_id.clone(),
                        run_id: self.turn().run_id.clone(),
                        item,
                    },
                    &mut events,
                );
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
                if !self.turn().items.iter().any(|item| item.item_id == item_id) {
                    let (category, summary) =
                        tool_summary(&tool_name, &arguments, None, true, None);
                    let item = self.new_item(
                        item_id.clone(),
                        ConversationItemContent::ToolCall {
                            tool_call_id: tool_call_id.clone(),
                            tool_name: tool_name.clone(),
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
                        &mut events,
                    );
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
                    self.emit(
                        ConversationEvent::ItemCompleted {
                            session_id: self.turn().session_id.clone(),
                            run_id: self.turn().run_id.clone(),
                            item,
                        },
                        &mut events,
                    );
                }
            }
            AgentEvent::Done { usage, .. } => {
                self.finish_assistant(ConversationStatus::Completed, &mut events);
                self.finish_reasoning(ConversationStatus::Completed, &mut events);
                self.finish_turn(ConversationStatus::Completed, None, usage, &mut events);
            }
            AgentEvent::Error { message } => {
                self.finish_assistant(ConversationStatus::Failed, &mut events);
                self.finish_reasoning(ConversationStatus::Failed, &mut events);
                self.finish_running_tools(ConversationStatus::Failed, &mut events);
                self.finish_turn(ConversationStatus::Failed, Some(message), None, &mut events);
            }
        }
        events
    }

    /// Pin a visible streamed draft to the completed original. Retries close
    /// the preceding draft independently of the enclosing turn.
    pub fn settle_draft(
        &mut self,
        status: ConversationStatus,
        source: mmdb::context::RecordPin,
        at: u64,
    ) -> Vec<ConversationEvent> {
        self.source = Some(source.clone());
        self.event_at_ms = at;
        let mut updates = Vec::new();
        for active in [self.active_assistant.take(), self.active_reasoning.take()]
            .into_iter()
            .flatten()
        {
            if let Some(mut item) = self.item(&active.item_id).cloned() {
                item.source = Some(source.clone());
                item.status = status;
                item.completed_at_ts = Some(at);
                item.revision += 1;
                self.emit(
                    ConversationEvent::ItemCompleted {
                        session_id: self.turn().session_id.clone(),
                        run_id: self.turn().run_id.clone(),
                        item,
                    },
                    &mut updates,
                );
            }
        }
        updates
    }

    pub fn interrupt(&mut self, error: impl Into<String>) -> Vec<ConversationEvent> {
        self.event_at_ms = now_u64();
        let mut events = Vec::new();
        self.finish_assistant(ConversationStatus::Interrupted, &mut events);
        self.finish_reasoning(ConversationStatus::Interrupted, &mut events);
        self.finish_running_tools(ConversationStatus::Interrupted, &mut events);
        self.finish_turn(
            ConversationStatus::Interrupted,
            Some(error.into()),
            None,
            &mut events,
        );
        events
    }

    fn ensure_assistant(&mut self, events: &mut Vec<ConversationEvent>) -> String {
        if let Some(active) = &self.active_assistant {
            return active.item_id.clone();
        }
        let item_id = self.next_item_id();
        let item = self.new_item(
            item_id,
            ConversationItemContent::AssistantMessage {
                text: String::new(),
            },
        );
        let item_id = item.item_id.clone();
        self.active_assistant = Some(ActiveItem {
            item_id: item_id.clone(),
        });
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

    fn ensure_reasoning(&mut self, events: &mut Vec<ConversationEvent>) -> String {
        if let Some(active) = &self.active_reasoning {
            return active.item_id.clone();
        }
        let item_id = self.next_item_id();
        let item = self.new_item(
            item_id,
            ConversationItemContent::Reasoning {
                text: String::new(),
            },
        );
        let item_id = item.item_id.clone();
        self.active_reasoning = Some(ActiveItem {
            item_id: item_id.clone(),
        });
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

    fn finish_assistant(
        &mut self,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        if let Some(active) = self.active_assistant.take() {
            self.complete_item(&active.item_id, status, events);
        }
    }

    fn finish_reasoning(
        &mut self,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        if let Some(active) = self.active_reasoning.take() {
            self.complete_item(&active.item_id, status, events);
        }
    }

    fn finish_running_tools(
        &mut self,
        status: ConversationStatus,
        events: &mut Vec<ConversationEvent>,
    ) {
        let item_ids = self
            .active_tools
            .drain()
            .map(|(_, tool)| tool.item_id)
            .collect::<Vec<_>>();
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
        self.turn()
            .items
            .iter()
            .find(|item| item.item_id == item_id)
    }

    fn next_item_id(&mut self) -> String {
        let id = format!(
            "{}:{}",
            self.message_id.as_deref().unwrap_or(&self.turn().run_id),
            self.next_sequence
        );
        id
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

pub fn tool_summary(
    tool_name: &str,
    arguments: &Value,
    result: Option<&Value>,
    success: bool,
    error: Option<&str>,
) -> (ToolCategory, String) {
    let category = tool_category(tool_name);
    if !success {
        return (
            category,
            format!(
                "{} failed{}",
                tool_action(tool_name, arguments),
                error
                    .filter(|error| !error.trim().is_empty())
                    .map(|error| format!(": {}", truncate(error, 80)))
                    .unwrap_or_default()
            ),
        );
    }

    let action = tool_action(tool_name, arguments);
    let detail = result.and_then(|value| match tool_name {
        "read" => value["file_size_bytes"]
            .as_u64()
            .map(|bytes| format!("{bytes} bytes")),
        "glob" => value["files"]
            .as_array()
            .map(|files| format!("{} files", files.len())),
        "grep" => value["matches"]
            .as_array()
            .map(|matches| format!("{} matches", matches.len())),
        "shell" => {
            let exit = value["exit_code"]
                .as_i64()
                .map(|code| format!("exit {code}"));
            let duration = value["duration_ms"].as_u64().map(format_duration_ms);
            match (exit, duration) {
                (Some(exit), Some(duration)) => Some(format!("{exit}, {duration}")),
                (Some(exit), None) => Some(exit),
                (None, Some(duration)) => Some(duration),
                (None, None) => None,
            }
        }
        "web_search" => value["results"]
            .as_array()
            .map(|results| format!("{} results", results.len())),
        "web_fetch" => {
            let status = value["status"].as_u64();
            let bytes = value["content"].as_str().map(str::len);
            match (status, bytes) {
                (Some(status), Some(bytes)) => Some(format!("HTTP {status}, {bytes} bytes")),
                (Some(status), None) => Some(format!("HTTP {status}")),
                (None, Some(bytes)) => Some(format!("{bytes} bytes")),
                (None, None) => None,
            }
        }
        _ => None,
    });
    (
        category,
        detail.map_or(action.clone(), |detail| format!("{action} ({detail})")),
    )
}

fn tool_category(tool_name: &str) -> ToolCategory {
    match tool_name {
        "read" | "glob" | "grep" => ToolCategory::Explore,
        "write" | "edit" => ToolCategory::Change,
        "web_search" | "web_fetch" => ToolCategory::Web,
        "shell" => ToolCategory::Command,
        "delegate" => ToolCategory::Delegate,
        _ => ToolCategory::Other,
    }
}

fn tool_action(tool_name: &str, arguments: &Value) -> String {
    match tool_name {
        "read" => format!("Read {}", value_text(arguments, "path", "file")),
        "write" => format!("Wrote {}", value_text(arguments, "path", "file")),
        "edit" => format!("Edited {}", value_text(arguments, "path", "file")),
        "glob" => format!("Matched {}", value_text(arguments, "pattern", "files")),
        "grep" => format!(
            "Searched for {}",
            value_text(arguments, "pattern", "content")
        ),
        "shell" => format!(
            "Ran {}",
            truncate(&value_text(arguments, "command", "command"), 96)
        ),
        "web_search" => format!(
            "Searched the web for {}",
            truncate(&value_text(arguments, "query", "query"), 80)
        ),
        "web_fetch" => format!(
            "Read {}",
            truncate(&value_text(arguments, "url", "page"), 96)
        ),
        "delegate" => format!(
            "Delegated {}",
            truncate(&value_text(arguments, "label", "task"), 64)
        ),
        _ => format!("Used {tool_name}"),
    }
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
    let prefix = chars.by_ref().take(max_chars).collect::<String>();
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

    fn projector() -> ConversationProjector {
        ConversationProjector::new(ConversationTurnRecord::new(
            "session",
            "run",
            RunKind::Chat,
            "hello",
        ))
    }

    #[test]
    fn projection_ignores_duplicate_deltas() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut projection = ConversationProjection::new(turn);
        let item = ConversationItemRecord {
            source: None,
            item_id: "answer".into(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Running,
            started_at_ts: 1,
            completed_at_ts: None,
            content: ConversationItemContent::AssistantMessage {
                text: String::new(),
            },
        };
        projection.apply(&ConversationEvent::ItemStarted {
            session_id: "session".into(),
            run_id: "run".into(),
            item,
        });
        let delta = ConversationEvent::ItemDelta {
            session_id: "session".into(),
            run_id: "run".into(),
            item_id: "answer".into(),
            revision: 2,
            delta: "hi".into(),
        };
        assert!(projection.apply(&delta));
        assert!(!projection.apply(&delta));
        assert_eq!(
            projection.turn.items[1].content,
            ConversationItemContent::AssistantMessage { text: "hi".into() }
        );
    }

    #[test]
    fn projector_preserves_tool_lineage_and_segments() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::Reasoning {
            delta: "think".into(),
        });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            arguments: serde_json::json!({"path": "src/lib.rs"}),
            effect_contract: miumiu_core::tool::ToolEffectContract::read_only(),
            memory_exposure: miumiu_core::tool::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            result: serde_json::json!({"file_size_bytes": 42}).to_string(),
            success: true,
            outcome: miumiu_core::tool::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "done".into(),
        });
        projector.apply_agent_event(AgentEvent::Done {
            stop_reason: StopReason::Stop,
            usage: Some(TokenUsage::default()),
        });

        assert_eq!(projector.turn().status, ConversationStatus::Completed);
        assert!(projector.turn().items.iter().any(|item| {
            matches!(
                &item.content,
                ConversationItemContent::ToolCall {
                    tool_call_id,
                    summary,
                    ..
                } if tool_call_id == "call-1" && summary.contains("42 bytes")
            )
        }));
        assert!(projector.turn().items.iter().any(|item| {
            matches!(
                &item.content,
                ConversationItemContent::AssistantMessage { text } if text == "done"
            )
        }));
    }

    #[test]
    fn orphan_tool_end_becomes_a_visible_item() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "mcp.weather".into(),
            tool_call_id: "orphan".into(),
            result: "{}".into(),
            success: false,
            outcome: miumiu_core::tool::ToolOutcome::FailedNoEffect,
            error: Some("offline".into()),
        });

        assert!(projector.turn().items.iter().any(|item| {
            item.item_id == "tool:orphan" && item.status == ConversationStatus::Failed
        }));
    }

    #[test]
    fn multiple_model_cycles_and_interleaved_tools_keep_stable_order() {
        let mut projector = projector();
        projector.apply_agent_event(AgentEvent::Reasoning {
            delta: "first thought".into(),
        });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "first answer".into(),
        });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 2 });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            arguments: serde_json::json!({"path":"one"}),
            effect_contract: miumiu_core::tool::ToolEffectContract::read_only(),
            memory_exposure: miumiu_core::tool::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            arguments: serde_json::json!({"pattern":"two"}),
            effect_contract: miumiu_core::tool::ToolEffectContract::read_only(),
            memory_exposure: miumiu_core::tool::MemoryExposureContract::none(),
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "grep".into(),
            tool_call_id: "call-2".into(),
            result: serde_json::json!({"matches":[]}).to_string(),
            success: true,
            outcome: miumiu_core::tool::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::ToolEnd {
            tool_name: "read".into(),
            tool_call_id: "call-1".into(),
            result: serde_json::json!({"file_size_bytes":1}).to_string(),
            success: true,
            outcome: miumiu_core::tool::ToolOutcome::Succeeded,
            error: None,
        });
        projector.apply_agent_event(AgentEvent::TurnStart { turn: 3 });
        projector.apply_agent_event(AgentEvent::TextDelta {
            delta: "final answer".into(),
        });
        projector.apply_agent_event(AgentEvent::Done {
            stop_reason: StopReason::Stop,
            usage: Some(TokenUsage::default()),
        });

        let turn = projector.turn();
        assert!(turn
            .items
            .windows(2)
            .all(|items| items[0].sequence < items[1].sequence));
        assert_eq!(
            turn.items
                .iter()
                .filter(|item| {
                    matches!(
                        item.content,
                        ConversationItemContent::AssistantMessage { .. }
                    )
                })
                .count(),
            2
        );
        assert!(["tool:call-1", "tool:call-2"].iter().all(|id| {
            turn.items
                .iter()
                .any(|item| item.item_id == *id && item.status == ConversationStatus::Completed)
        }));
    }

    #[test]
    fn failure_and_interrupt_finalize_active_items() {
        let mut failed = projector();
        failed.apply_agent_event(AgentEvent::Reasoning {
            delta: "thinking".into(),
        });
        failed.apply_agent_event(AgentEvent::ToolStart {
            tool_name: "shell".into(),
            tool_call_id: "call".into(),
            arguments: serde_json::json!({"command":"false"}),
            effect_contract: miumiu_core::tool::ToolEffectContract::non_idempotent_write(),
            memory_exposure: miumiu_core::tool::MemoryExposureContract::none(),
        });
        failed.apply_agent_event(AgentEvent::Error {
            message: "provider failed".into(),
        });
        assert_eq!(failed.turn().status, ConversationStatus::Failed);
        assert!(failed
            .turn()
            .items
            .iter()
            .all(|item| { item.sequence == 0 || item.status != ConversationStatus::Running }));

        let mut interrupted = projector();
        interrupted.apply_agent_event(AgentEvent::TextDelta {
            delta: "partial".into(),
        });
        let events = interrupted.interrupt("cancelled");
        assert!(matches!(
            events.last(),
            Some(ConversationEvent::TurnCompleted {
                status: ConversationStatus::Interrupted,
                ..
            })
        ));
        assert_eq!(
            interrupted.turn().items[1].status,
            ConversationStatus::Interrupted
        );
    }

    #[test]
    fn duplicate_boundary_events_are_idempotent() {
        let turn = ConversationTurnRecord::new("session", "run", RunKind::Chat, "hello");
        let mut projection = ConversationProjection::new(turn.clone());
        let start = ConversationEvent::TurnStarted {
            session_id: "session".into(),
            run_id: "run".into(),
            turn,
        };
        assert!(!projection.apply(&start));

        let completed = ConversationEvent::TurnCompleted {
            session_id: "session".into(),
            run_id: "run".into(),
            status: ConversationStatus::Completed,
            completed_at_ts: 2,
            error: None,
            usage: None,
        };
        assert!(projection.apply(&completed));
        assert!(!projection.apply(&completed));
    }

    #[test]
    fn cancelled_is_a_first_class_terminal_conversation_status() {
        assert_eq!(
            serde_json::to_value(ConversationStatus::Cancelled).unwrap(),
            serde_json::json!("cancelled")
        );
    }
}
