//! Durable conversation records, session events and resident lifecycle.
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
